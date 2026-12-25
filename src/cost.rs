//! usage × pricing → 成本（美元）。pricing 单位为每百万 token。
//!
//! 用的是底座的 [`Usage`]：它的口径是「`input_tokens` 不含缓存命中部分」，
//! 缓存读写各算各的，所以这里不会把缓存部分重复计费。

use crate::provider::Usage;
use crate::registry::Pricing;

const PER_MILLION: f64 = 1_000_000.0;

/// 计算单次 usage 的成本（USD）。
///
/// cache_read/write 有单价时单独计价；缺省单价则按 0 处理。
/// 缓存写入按 TTL 分两档：目录里的 `cache_write` 是 5 分钟档（Anthropic 1.25× 输入价），
/// 1 小时档是 2× 输入价 —— 底座已经把 `ephemeral_5m` / `ephemeral_1h` 拆出来了，
/// 不能按同一个单价算，否则用了 1h 的会话会少算约 60%。
pub fn compute(usage: &Usage, pricing: &Pricing) -> f64 {
    let input = usage.input_tokens as f64 / PER_MILLION * pricing.input;
    let output = usage.output_tokens as f64 / PER_MILLION * pricing.output;
    let cache_read =
        usage.cache.read_tokens as f64 / PER_MILLION * pricing.cache_read.unwrap_or(0.0);
    let cache_write = match pricing.cache_write {
        None => 0.0,
        Some(five_min) => {
            let write = &usage.cache.write;
            // total 是总写入量；拆分缺省（老网关只报 total）时全按 5 分钟档算。
            let (w5, w1h) = if write.total == 0 && write.ephemeral_5m + write.ephemeral_1h > 0 {
                (write.ephemeral_5m, write.ephemeral_1h)
            } else {
                let one_hour = write.ephemeral_1h.min(write.total);
                (write.total - one_hour, one_hour)
            };
            let one_hour_price = pricing.input * 2.0;
            w5 as f64 / PER_MILLION * five_min + w1h as f64 / PER_MILLION * one_hour_price
        }
    };
    input + output + cache_read + cache_write
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::CacheUsage;

    fn usage(input: u32, output: u32, read: u32, write: u32) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            cache: CacheUsage {
                read_tokens: read,
                write: crate::provider::CacheWriteUsage {
                    total: write,
                    ..Default::default()
                },
            },
            ..Default::default()
        }
    }

    fn pricing() -> Pricing {
        Pricing {
            input: 3.0,
            output: 15.0,
            cache_write: Some(3.75),
            cache_read: Some(0.30),
        }
    }

    #[test]
    fn basic_input_output() {
        // 3.0 + 15.0 = 18.0
        assert!((compute(&usage(1_000_000, 1_000_000, 0, 0), &pricing()) - 18.0).abs() < 1e-9);
    }

    #[test]
    fn includes_cache() {
        // 0.30 + 3.75 = 4.05
        assert!((compute(&usage(0, 0, 1_000_000, 1_000_000), &pricing()) - 4.05).abs() < 1e-9);
    }

    #[test]
    fn missing_cache_price_is_zero() {
        let p = Pricing {
            input: 3.0,
            output: 15.0,
            cache_write: None,
            cache_read: None,
        };
        assert_eq!(compute(&usage(0, 0, 1_000_000, 1_000_000), &p), 0.0);
    }

    fn split_usage(e5: u32, e1h: u32) -> Usage {
        Usage {
            cache: CacheUsage {
                read_tokens: 0,
                write: crate::provider::CacheWriteUsage {
                    total: e5 + e1h,
                    ephemeral_5m: e5,
                    ephemeral_1h: e1h,
                },
            },
            ..Default::default()
        }
    }

    #[test]
    fn one_hour_cache_write_costs_twice_input_price() {
        // 1h 档：2 × 3.0 = 6.0 / M，不是目录里的 5m 价 3.75。
        let got = compute(&split_usage(0, 1_000_000), &pricing());
        assert!((got - 6.0).abs() < 1e-9, "{got}");
    }

    #[test]
    fn cache_write_ttls_are_priced_separately() {
        // 5m: 3.75，1h: 6.0 → 9.75
        let got = compute(&split_usage(1_000_000, 1_000_000), &pricing());
        assert!((got - 9.75).abs() < 1e-9, "{got}");
    }

    #[test]
    fn missing_split_falls_back_to_total_at_five_minute_price() {
        // 老网关只报 total、不报拆分：按 5 分钟档算。
        let got = compute(&usage(0, 0, 0, 1_000_000), &pricing());
        assert!((got - 3.75).abs() < 1e-9, "{got}");
    }
}
