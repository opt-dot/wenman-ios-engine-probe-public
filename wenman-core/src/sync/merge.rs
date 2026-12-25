//! 合并原语（P1-4）：LWW / G-counter / per-device register / OR-set / 墓碑。
//!
//! 为什么需要它们：v3 的同步包是**整包覆盖**——两台设备同时改同一字段时，
//! "谁的包后到谁赢"，而且会顺手把对方改的别的字段一起盖回去。v4 把每个字段的
//! 合并规则写死成可交换、可结合、幂等的函数，应用顺序就不重要了，最终一定收敛。
//!
//! 所有顺序号都是 `u64`，由**段的消息号 + 段内偏移**给出（见 bus 层），
//! 不依赖本机时间。相同顺序时用设备名做确定性的 tie-break，保证所有设备
//! 在完全相同的输入上算出相同结果。
//!
//! 这里全部是纯数据结构：不碰 DB、不碰网络、不读时钟。

use std::collections::{BTreeMap, BTreeSet};

/// 带全序的 LWW 值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lww<T> {
    pub order: u64,
    /// 写这个值的设备（顺序相同时用来打破平局，必须稳定）
    pub dev: String,
    pub value: T,
}

impl<T: Clone + PartialEq + Ord> Lww<T> {
    pub fn new(order: u64, dev: &str, value: T) -> Self {
        Self {
            order,
            dev: dev.to_string(),
            value,
        }
    }

    /// 两个值合并：order 大者胜；order 相同取 dev 字典序**更大**的
    /// （只要所有设备用同一条规则，谁大谁小无所谓）；dev 也相同就保留本地。
    pub fn merge(&self, other: &Self) -> Self {
        match self.order.cmp(&other.order) {
            std::cmp::Ordering::Greater => self.clone(),
            std::cmp::Ordering::Less => other.clone(),
            std::cmp::Ordering::Equal => match other.dev.cmp(&self.dev) {
                std::cmp::Ordering::Greater => other.clone(),
                std::cmp::Ordering::Less => self.clone(),
                // 同一设备在同一 order 写了两次（正常不会发生）：用值兜底，
                // 保证 merge 仍然可交换，否则两端会算出不同结果。
                std::cmp::Ordering::Equal => {
                    if other.value > self.value {
                        other.clone()
                    } else {
                        self.clone()
                    }
                }
            },
        }
    }
}

/// `Option<Lww>` 的合并：`None` 是单位元。
pub fn lww_merge<T: Clone + PartialEq + Ord>(
    local: Option<Lww<T>>,
    remote: Option<Lww<T>>,
) -> Option<Lww<T>> {
    match (local, remote) {
        (Some(left), Some(right)) => Some(left.merge(&right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

/// 只看增量的计数器（每设备一个格子，合并取每格 max）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GCounter {
    counts: BTreeMap<String, u64>,
}

impl GCounter {
    pub fn new() -> Self {
        Self::default()
    }

    /// 某设备增加 `n`。只增不减。
    pub fn add(&mut self, dev: &str, n: u64) {
        *self.counts.entry(dev.to_string()).or_insert(0) += n;
    }

    pub fn merge(&self, other: &Self) -> Self {
        let mut merged = self.counts.clone();
        for (dev, count) in &other.counts {
            let slot = merged.entry(dev.clone()).or_insert(0);
            *slot = (*slot).max(*count);
        }
        Self { counts: merged }
    }

    pub fn value(&self) -> u64 {
        self.counts.values().sum()
    }

    pub fn of(&self, dev: &str) -> u64 {
        self.counts.get(dev).copied().unwrap_or(0)
    }
}

/// 每设备寄存器：保留每台设备最后一次写的值，读取时取"顺序最大"的那台。
///
/// 用于"播放进度"这类**同一时刻只有一个设备在写**的字段：
/// 合并后每台设备都能看到"最近一次播放是谁、到哪了"，且顺序完全由消息号决定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRegister<T> {
    entries: BTreeMap<String, (u64, T)>,
}

impl<T> Default for DeviceRegister<T> {
    fn default() -> Self {
        Self { entries: BTreeMap::new() }
    }
}

impl<T: Clone> DeviceRegister<T> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&mut self, dev: &str, order: u64, value: T) {
        let replace = match self.entries.get(dev) {
            Some((current, _)) => order > *current,
            None => true,
        };
        if replace {
            self.entries.insert(dev.to_string(), (order, value));
        }
    }

    pub fn merge(&self, other: &Self) -> Self {
        let mut merged = self.entries.clone();
        for (dev, (order, value)) in &other.entries {
            let replace = match merged.get(dev) {
                Some((current, _)) => *order > *current,
                None => true,
            };
            if replace {
                merged.insert(dev.clone(), (*order, value.clone()));
            }
        }
        Self { entries: merged }
    }

    /// 取顺序最大的那台设备的值（顺序相同按设备名）。
    pub fn read(&self) -> Option<(String, u64, T)> {
        self.entries
            .iter()
            .max_by(|(dev_a, (order_a, _)), (dev_b, (order_b, _))| {
                order_a.cmp(order_b).then_with(|| dev_a.cmp(dev_b))
            })
            .map(|(dev, (order, value))| (dev.clone(), *order, value.clone()))
    }
}

/// OR-set：元素带"添加者标签"，删除只删自己看见的标签。
///
/// 经典 add-wins：A 删除了它看到的 `x`，B 同时加了 `x` —— 合并后 `x` 仍在，
/// 因为 B 的标签没被 A 看见、也就没被删掉。这比"最后写赢"更符合"不要静默丢内容"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrSet<T: Ord + Clone> {
    entries: BTreeMap<T, BTreeSet<String>>,
}

impl<T: Ord + Clone> Default for OrSet<T> {
    fn default() -> Self {
        Self { entries: BTreeMap::new() }
    }
}

impl<T: Ord + Clone> OrSet<T> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, dev: &str, value: T) {
        self.entries.entry(value).or_default().insert(dev.to_string());
    }

    /// 只移除 `dev` 自己加过的标签。
    pub fn remove(&mut self, dev: &str, value: &T) {
        if let Some(tags) = self.entries.get_mut(value) {
            tags.remove(dev);
            if tags.is_empty() {
                self.entries.remove(value);
            }
        }
    }

    pub fn contains(&self, value: &T) -> bool {
        self.entries.get(value).map(|tags| !tags.is_empty()).unwrap_or(false)
    }

    pub fn elements(&self) -> Vec<T> {
        self.entries.keys().cloned().collect()
    }

    pub fn merge(&self, other: &Self) -> Self {
        let mut merged = self.entries.clone();
        for (value, tags) in &other.entries {
            merged
                .entry(value.clone())
                .or_default()
                .extend(tags.iter().cloned());
        }
        Self { entries: merged }
    }
}

/// 墓碑寄存器：`key -> 删除顺序`。remove-wins：删除顺序 >= 添加顺序即视为删除。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TombstoneRegister {
    deleted: BTreeMap<String, u64>,
}

impl TombstoneRegister {
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一次删除；同一 key 只保留最大的删除顺序。
    pub fn tombstone(&mut self, key: &str, order: u64) {
        let slot = self.deleted.entry(key.to_string()).or_insert(0);
        *slot = (*slot).max(order);
    }

    pub fn delete_order(&self, key: &str) -> Option<u64> {
        self.deleted.get(key).copied()
    }

    /// 给定一次添加的顺序，判断这个 key 现在是否算删除。
    pub fn is_deleted(&self, key: &str, add_order: u64) -> bool {
        self.deleted
            .get(key)
            .map(|delete_order| *delete_order >= add_order)
            .unwrap_or(false)
    }

    pub fn merge(&self, other: &Self) -> Self {
        let mut merged = self.deleted.clone();
        for (key, order) in &other.deleted {
            let slot = merged.entry(key.clone()).or_insert(0);
            *slot = (*slot).max(*order);
        }
        Self { deleted: merged }
    }

    pub fn len(&self) -> usize {
        self.deleted.len()
    }

    pub fn is_empty(&self) -> bool {
        self.deleted.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 确定性 xorshift（不引 proptest：离线装不上；性质测试用固定种子循环）。
    struct Rng(u64);
    impl Rng {
        fn new(seed: u64) -> Self {
            Self(seed | 1)
        }
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn range(&mut self, upper: u64) -> u64 {
            self.next() % upper
        }
        fn dev(&mut self) -> &'static str {
            match self.range(3) {
                0 => "dev-a",
                1 => "dev-b",
                _ => "dev-c",
            }
        }
    }

    fn merge_three(a: &Lww<u64>, b: &Lww<u64>, c: &Lww<u64>) -> Lww<u64> {
        a.merge(b).merge(c)
    }

    #[test]
    fn lww_merge_is_commutative() {
        let mut rng = Rng::new(7);
        for _ in 0..500 {
            let a = Lww::new(rng.range(100), rng.dev(), rng.range(1000));
            let b = Lww::new(rng.range(100), rng.dev(), rng.range(1000));
            assert_eq!(a.merge(&b), b.merge(&a), "交换律");
        }
    }

    #[test]
    fn lww_merge_is_associative() {
        let mut rng = Rng::new(11);
        for _ in 0..500 {
            let a = Lww::new(rng.range(100), rng.dev(), rng.range(1000));
            let b = Lww::new(rng.range(100), rng.dev(), rng.range(1000));
            let c = Lww::new(rng.range(100), rng.dev(), rng.range(1000));
            assert_eq!(
                merge_three(&a, &b, &c),
                a.merge(&b.merge(&c)),
                "结合律"
            );
        }
    }

    #[test]
    fn lww_merge_is_idempotent() {
        let mut rng = Rng::new(13);
        for _ in 0..500 {
            let a = Lww::new(rng.range(100), rng.dev(), rng.range(1000));
            assert_eq!(a.merge(&a), a, "幂等");
        }
    }

    #[test]
    fn lww_none_is_identity() {
        let value = Lww::new(5, "dev-a", 9u64);
        assert_eq!(lww_merge(None, Some(value.clone())), Some(value.clone()));
        assert_eq!(lww_merge(Some(value.clone()), None), Some(value));
        assert_eq!(lww_merge::<u64>(None, None), None);
    }

    #[test]
    fn lww_tie_break_is_stable_across_devices() {
        // 相同 order、不同 dev：三台设备用同样两条记录，合并结果必须一致
        let a = Lww::new(10, "dev-a", "A".to_string());
        let b = Lww::new(10, "dev-b", "B".to_string());
        assert_eq!(a.merge(&b), b.merge(&a));
        assert_eq!(a.merge(&b), b);
    }

    #[test]
    fn gcounter_merge_is_commutative_and_monotonic() {
        let mut rng = Rng::new(17);
        for _ in 0..500 {
            let mut left = GCounter::new();
            let mut right = GCounter::new();
            for _ in 0..3 {
                left.add(rng.dev(), rng.range(10));
                right.add(rng.dev(), rng.range(10));
            }
            let merged = left.merge(&right);
            assert_eq!(merged, right.merge(&left), "交换律");
            assert!(merged.value() >= left.value());
            assert!(merged.value() >= right.value());
        }
    }

    #[test]
    fn gcounter_merge_is_associative_and_idempotent() {
        let mut rng = Rng::new(19);
        for _ in 0..300 {
            let mut a = GCounter::new();
            let mut b = GCounter::new();
            let mut c = GCounter::new();
            for _ in 0..3 {
                a.add(rng.dev(), rng.range(5));
                b.add(rng.dev(), rng.range(5));
                c.add(rng.dev(), rng.range(5));
            }
            assert_eq!(a.merge(&b.merge(&c)), a.merge(&b).merge(&c), "结合律");
            assert_eq!(a.merge(&a), a, "幂等");
        }
    }

    #[test]
    fn device_register_converges_under_any_order() {
        let mut rng = Rng::new(23);
        for _ in 0..300 {
            let mut a: DeviceRegister<i64> = DeviceRegister::new();
            let mut b: DeviceRegister<i64> = DeviceRegister::new();
            let mut c: DeviceRegister<i64> = DeviceRegister::new();
            for _ in 0..4 {
                a.set(rng.dev(), rng.range(100), rng.range(1000) as i64);
                b.set(rng.dev(), rng.range(100), rng.range(1000) as i64);
                c.set(rng.dev(), rng.range(100), rng.range(1000) as i64);
            }
            let left = a.merge(&b).merge(&c);
            let right = a.merge(&b.merge(&c));
            assert_eq!(left, right);
            assert_eq!(left.read(), right.read());
        }
    }

    #[test]
    fn device_register_keeps_latest_per_device() {
        let mut register = DeviceRegister::new();
        register.set("dev-a", 10, 100);
        register.set("dev-a", 5, 50); // 旧顺序不能覆盖
        assert_eq!(register.read(), Some(("dev-a".to_string(), 10, 100)));
        register.set("dev-b", 20, 200);
        assert_eq!(register.read(), Some(("dev-b".to_string(), 20, 200)));
    }

    #[test]
    fn orset_add_wins_over_concurrent_remove() {
        // A 删自己看到的 x，B 同时加 x：合并后 x 仍在
        let mut a: OrSet<String> = OrSet::new();
        a.add("dev-a", "x".to_string());
        let mut b = a.clone();
        a.remove("dev-a", &"x".to_string());
        assert!(!a.contains(&"x".to_string()));
        b.add("dev-b", "x".to_string());
        let merged = a.merge(&b);
        assert!(merged.contains(&"x".to_string()), "add-wins");
    }

    #[test]
    fn orset_remove_is_per_tag_and_idempotent() {
        let mut set: OrSet<String> = OrSet::new();
        set.add("dev-a", "x".to_string());
        set.add("dev-b", "x".to_string());
        set.remove("dev-a", &"x".to_string());
        assert!(set.contains(&"x".to_string()), "B 的标签还在");
        set.remove("dev-b", &"x".to_string());
        assert!(!set.contains(&"x".to_string()));
        // 重复删/合并不改变结果
        set.remove("dev-b", &"x".to_string());
        assert_eq!(set.merge(&set), set);
    }

    #[test]
    fn orset_random_ops_converge() {
        let mut rng = Rng::new(29);
        for _ in 0..200 {
            let mut a: OrSet<u64> = OrSet::new();
            let mut b: OrSet<u64> = OrSet::new();
            for _ in 0..5 {
                a.add(rng.dev(), rng.range(6));
                b.add(rng.dev(), rng.range(6));
            }
            for _ in 0..3 {
                a.remove(rng.dev(), &rng.range(6));
                b.remove(rng.dev(), &rng.range(6));
            }
            assert_eq!(a.merge(&b), b.merge(&a));
            assert_eq!(a.merge(&b).merge(&a), a.merge(&b), "幂等");
        }
    }

    #[test]
    fn tombstone_remove_wins_and_never_resurrects() {
        let mut tombstones = TombstoneRegister::new();
        tombstones.tombstone("doc#1", 100);
        assert!(tombstones.is_deleted("doc#1", 50), "删除晚于添加 → 已删");
        assert!(tombstones.is_deleted("doc#1", 100), "同序号按删除算（>=）");
        assert!(!tombstones.is_deleted("doc#1", 200), "添加更晚 → 不该复活？");
        // 语义是 remove-wins：只有"添加顺序更晚"才算复活；这里 200 > 100 视为新添加
        tombstones.tombstone("doc#1", 150);
        assert!(tombstones.is_deleted("doc#1", 140));
    }

    #[test]
    fn tombstone_merge_is_commutative_and_idempotent() {
        let mut rng = Rng::new(31);
        for _ in 0..300 {
            let mut a = TombstoneRegister::new();
            let mut b = TombstoneRegister::new();
            for _ in 0..4 {
                a.tombstone(&format!("doc#{}", rng.range(8)), rng.range(100));
                b.tombstone(&format!("doc#{}", rng.range(8)), rng.range(100));
            }
            assert_eq!(a.merge(&b), b.merge(&a));
            assert_eq!(a.merge(&a), a);
        }
    }

    #[test]
    fn tombstone_random_three_way_merge_converges() {
        let mut rng = Rng::new(37);
        for _ in 0..200 {
            let mut a = TombstoneRegister::new();
            let mut b = TombstoneRegister::new();
            let mut c = TombstoneRegister::new();
            for _ in 0..4 {
                let key = format!("doc#{}", rng.range(5));
                a.tombstone(&key, rng.range(100));
                let key = format!("doc#{}", rng.range(5));
                b.tombstone(&key, rng.range(100));
                let key = format!("doc#{}", rng.range(5));
                c.tombstone(&key, rng.range(100));
            }
            assert_eq!(a.merge(&b).merge(&c), a.merge(&b.merge(&c)));
        }
    }
}
