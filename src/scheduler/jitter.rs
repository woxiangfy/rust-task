//! 抖动延迟：把同一 cron 锚点的多次执行在时间上摊开，避免整点齐发。
//!
//! 只做「[0, jitter_secs] 闭区间均匀采样」一件事。随机源是自带的 SplitMix64，
//! 不引入 rand 依赖；同种子序列可复现，测试因此能锁定闭区间两端行为。

/// 轻量级确定性伪随机数生成器（SplitMix64）。
/// 抖动延迟不属于安全场景，无需引入 rand 依赖；同种子序列确定可复现，便于单元测试。
pub(super) struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// 以给定种子创建
    pub(super) fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// 产生下一个 u64 随机数
    pub(super) fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// 在 [0, jitter_secs] 闭区间内均匀抽取一个延迟秒数（纯函数，注入生成器便于测试）。
/// jitter_secs 为 0 时直接返回 0，即精确定时。
pub(super) fn random_delay_secs(jitter_secs: u64, rng: &mut SplitMix64) -> u64 {
    if jitter_secs == 0 {
        return 0;
    }
    // 128 位乘法取高位，避免简单取模带来的概率偏差
    let range = jitter_secs as u128 + 1;
    ((rng.next_u64() as u128 * range) >> 64) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_random_delay_zero_when_jitter_disabled() {
        // jitter=0 时无论生成器状态如何都返回 0（精确定时）
        let mut rng = SplitMix64::new(42);
        assert_eq!(random_delay_secs(0, &mut rng), 0);
        assert_eq!(random_delay_secs(0, &mut rng), 0);
    }

    #[test]
    fn test_random_delay_deterministic_and_in_range() {
        // 同种子序列确定可复现，且所有值落在闭区间 [0, jitter_secs]
        let mut seq_a = Vec::new();
        let mut rng_a = SplitMix64::new(123456);
        for _ in 0..500 {
            seq_a.push(random_delay_secs(1200, &mut rng_a));
        }

        let mut seq_b = Vec::new();
        let mut rng_b = SplitMix64::new(123456);
        for _ in 0..500 {
            seq_b.push(random_delay_secs(1200, &mut rng_b));
        }

        assert_eq!(seq_a, seq_b, "相同种子的随机序列必须一致");
        assert!(seq_a.iter().all(|&d| d <= 1200), "延迟不得超过抖动上限");
    }

    #[test]
    fn test_random_delay_covers_both_bounds() {
        // jitter=1 时只有 0/1 两个取值，足够多次抽样两端都应可达，
        // 证明延迟区间是包含端点的闭区间 [0, jitter_secs]
        let mut values = std::collections::HashSet::new();
        let mut rng = SplitMix64::new(987654321);
        for _ in 0..200 {
            values.insert(random_delay_secs(1, &mut rng));
        }
        assert!(values.contains(&0), "区间下界 0 应可达");
        assert!(values.contains(&1), "区间上界 1 应可达");
    }
}
