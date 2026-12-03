// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachePressureValidationReport {
    pub iterations: usize,
    pub memory_admitted: u64,
    pub pmem_admitted: u64,
    pub ssd_admitted: u64,
    pub rejected: u64,
    pub observed_evictions: u64,
    pub observed_disk_refills: u64,
    #[serde(default)]
    pub observed_ssd_evictions: u64,
    #[serde(default)]
    pub observed_hotness_promotions: u64,
    pub passed: bool,
    pub reasons: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheReplacementPolicySoakReport {
    pub iterations: usize,
    pub hot_key_count: usize,
    pub cold_key_count: usize,
    #[serde(default)]
    pub pmem_tier_configured: bool,
    pub hot_memory_survivors: usize,
    pub cold_memory_survivors: usize,
    pub pinned_memory_survived: bool,
    pub restart_disk_refill_ready: bool,
    pub observed_evictions: u64,
    pub observed_pinned_skips: u64,
    pub observed_disk_refills: u64,
    #[serde(default)]
    pub observed_pmem_hits: u64,
    #[serde(default)]
    pub observed_pmem_fills: u64,
    #[serde(default)]
    pub observed_pmem_evictions: u64,
    #[serde(default)]
    pub observed_pmem_admissions: u64,
    #[serde(default)]
    pub observed_async_writeback_backpressure: u64,
    #[serde(default)]
    pub async_writeback_max_queue_depth: u64,
    #[serde(default)]
    pub async_writeback_max_queue_bytes: u64,
    pub get_latency_samples: u64,
    pub put_latency_samples: u64,
    #[serde(default)]
    pub read_through_latency_samples: u64,
    #[serde(default)]
    pub read_through_latency_max_micros: u64,
    #[serde(default)]
    pub refill_latency_samples: u64,
    #[serde(default)]
    pub refill_latency_max_micros: u64,
    #[serde(default)]
    pub writeback_latency_samples: u64,
    #[serde(default)]
    pub writeback_latency_max_micros: u64,
    #[serde(default)]
    pub eviction_latency_samples: u64,
    #[serde(default)]
    pub eviction_latency_max_micros: u64,
    #[serde(default)]
    pub compaction_latency_samples: u64,
    #[serde(default)]
    pub compaction_latency_max_micros: u64,
    #[serde(default)]
    pub read_through_latency_bucketed: bool,
    #[serde(default)]
    pub refill_latency_bucketed: bool,
    #[serde(default)]
    pub writeback_latency_bucketed: bool,
    #[serde(default)]
    pub eviction_latency_bucketed: bool,
    #[serde(default)]
    pub compaction_latency_bucketed: bool,
    pub passed: bool,
    pub reasons: Vec<String>,
}

pub fn validate_cache_pressure_policy(
    policy: CacheTieringPolicy,
    requests: &[CacheAdmissionRequest],
    stats: CacheStats,
) -> CachePressureValidationReport {
    let mut report = CachePressureValidationReport {
        iterations: requests.len(),
        observed_evictions: stats.memory_evictions,
        observed_disk_refills: stats.disk_hits,
        observed_ssd_evictions: stats.ssd_evictions,
        observed_hotness_promotions: stats.hotness_promotions,
        ..CachePressureValidationReport::default()
    };
    for request in requests {
        match policy.decide(request).tier {
            CacheTier::Memory => report.memory_admitted += 1,
            CacheTier::Pmem => report.pmem_admitted += 1,
            CacheTier::Ssd => report.ssd_admitted += 1,
            CacheTier::Reject => report.rejected += 1,
        }
    }
    if report.memory_admitted == 0 {
        report.reasons.push("missing_memory_admission".to_string());
    }
    if report.ssd_admitted == 0 {
        report.reasons.push("missing_ssd_admission".to_string());
    }
    if policy.pmem_capacity_bytes > 0 && report.pmem_admitted == 0 {
        report.reasons.push("missing_pmem_admission".to_string());
    }
    if report.rejected == 0 {
        report.reasons.push("missing_rejection_case".to_string());
    }
    if stats.memory_evictions == 0 {
        report
            .reasons
            .push("missing_eviction_observation".to_string());
    }
    if stats.disk_hits == 0 {
        report
            .reasons
            .push("missing_disk_refill_observation".to_string());
    }
    report.passed = report.reasons.is_empty();
    report
}

fn latency_bucket_count(
    le_10us: u64,
    le_100us: u64,
    le_1ms: u64,
    le_10ms: u64,
    gt_10ms: u64,
) -> u64 {
    le_10us
        .saturating_add(le_100us)
        .saturating_add(le_1ms)
        .saturating_add(le_10ms)
        .saturating_add(gt_10ms)
}

/// How values are encoded before they are stored.
///
/// **The default is `Zstd { level: 1 }`, not `None`.** Either way the codec
/// applies only to values of at least `min_compress_bytes`; smaller values are
/// stored raw, and a value that fails to compress is also stored raw rather
/// than growing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheCompression {
    None,
    Zstd { level: i32 },
}

impl Default for CacheCompression {
    fn default() -> Self {
        Self::Zstd { level: 1 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheBlockOptions {
    pub compression: CacheCompression,
    pub min_compress_bytes: usize,
}

impl Default for CacheBlockOptions {
    fn default() -> Self {
        Self {
            compression: CacheCompression::default(),
            min_compress_bytes: 128,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheGcReport {
    pub shard_id: ShardId,
    pub memory_entries_removed: usize,
    pub disk_bytes_removed: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheEntryInfo {
    pub shard_id: ShardId,
    pub namespace: String,
    pub record_key: String,
    pub selector: String,
    pub memory_bytes: u64,
    #[serde(default)]
    pub pmem_bytes: u64,
    pub disk_bytes: u64,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub block_kind: Option<CacheBlockKind>,
    #[serde(default)]
    pub routing_slot: Option<u32>,
    #[serde(default)]
    pub hotness: u32,
    #[serde(default)]
    pub hits: u64,
    #[serde(default)]
    pub last_access_epoch: u64,
    #[serde(default)]
    pub admission_reason: Option<CacheAdmissionReason>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheEvictionReport {
    pub memory_evictions: u64,
    pub memory_capacity_evictions: u64,
    pub memory_cold_evictions: u64,
    pub memory_low_hit_evictions: u64,
    pub memory_stale_evictions: u64,
    pub memory_pinned_skips: u64,
    #[serde(default)]
    pub pmem_evictions: u64,
    #[serde(default)]
    pub pmem_capacity_evictions: u64,
    #[serde(default)]
    pub pmem_pinned_skips: u64,
    pub ssd_evictions: u64,
    pub ssd_capacity_evictions: u64,
    pub ssd_cold_evictions: u64,
    pub ssd_low_hit_evictions: u64,
    pub ssd_stale_evictions: u64,
    pub ssd_pinned_skips: u64,
    pub sampled_eviction_groups: u64,
    pub memory_slot_evictions: u64,
    pub ssd_slot_evictions: u64,
    pub replacement_policy: CacheReplacementPolicy,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheWritebackBackpressureReport {
    pub ssd_write_through_enabled: bool,
    pub write_through_admissions: u64,
    pub ssd_admission_rejections: u64,
    pub ssd_evictions: u64,
    pub ssd_oversize_rejections: u64,
    pub backpressure_events: u64,
    pub bounded_queue_ready: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheLatencyMetricsReport {
    pub get_count: u64,
    pub get_avg_us: u64,
    #[serde(default)]
    pub get_p50_us: u64,
    #[serde(default)]
    pub get_p95_us: u64,
    #[serde(default)]
    pub get_p99_us: u64,
    pub get_max_us: u64,
    pub put_count: u64,
    pub put_avg_us: u64,
    #[serde(default)]
    pub put_p50_us: u64,
    #[serde(default)]
    pub put_p95_us: u64,
    #[serde(default)]
    pub put_p99_us: u64,
    pub put_max_us: u64,
    #[serde(default)]
    pub read_through_count: u64,
    #[serde(default)]
    pub read_through_avg_us: u64,
    #[serde(default)]
    pub read_through_p50_us: u64,
    #[serde(default)]
    pub read_through_p95_us: u64,
    #[serde(default)]
    pub read_through_p99_us: u64,
    #[serde(default)]
    pub read_through_max_us: u64,
    #[serde(default)]
    pub refill_count: u64,
    #[serde(default)]
    pub refill_avg_us: u64,
    #[serde(default)]
    pub refill_p50_us: u64,
    #[serde(default)]
    pub refill_p95_us: u64,
    #[serde(default)]
    pub refill_p99_us: u64,
    #[serde(default)]
    pub refill_max_us: u64,
    #[serde(default)]
    pub writeback_count: u64,
    #[serde(default)]
    pub writeback_avg_us: u64,
    #[serde(default)]
    pub writeback_p50_us: u64,
    #[serde(default)]
    pub writeback_p95_us: u64,
    #[serde(default)]
    pub writeback_p99_us: u64,
    #[serde(default)]
    pub writeback_max_us: u64,
    #[serde(default)]
    pub eviction_count: u64,
    #[serde(default)]
    pub eviction_avg_us: u64,
    #[serde(default)]
    pub eviction_p50_us: u64,
    #[serde(default)]
    pub eviction_p95_us: u64,
    #[serde(default)]
    pub eviction_p99_us: u64,
    #[serde(default)]
    pub eviction_max_us: u64,
    #[serde(default)]
    pub compaction_count: u64,
    #[serde(default)]
    pub compaction_avg_us: u64,
    #[serde(default)]
    pub compaction_p50_us: u64,
    #[serde(default)]
    pub compaction_p95_us: u64,
    #[serde(default)]
    pub compaction_p99_us: u64,
    #[serde(default)]
    pub compaction_max_us: u64,
    pub histogram_ready: bool,
}

/// The replacement policies this crate actually implements.
///
/// Distinct from [`ReplacementPolicyKind`], which also has a `MaxCode`
/// sentinel. That sentinel resolves to the default weighted policy.
///
/// Defaults to `WeightedHotnessLru`.
/// Which entry a tier gives up when it needs room.
///
/// `WeightedHotnessLru` reduces an entry to one number -- a hotness that
/// combines what the caller said at write time with what reading has since
/// added -- and gives up the lowest. It follows a working set well and it can
/// be talked into keeping something nobody has read, because a large enough
/// hint outranks the evidence of a read.
///
/// `Slru` puts every entry in one of two segments first: probationary until it
/// has been read [`SLRU_PROTECTED_HITS`] times, protected after. A protected
/// entry is not weighed against a probationary one at all, so a burst of
/// entries seen once cannot displace the set that has been asked for again,
/// however hot the burst is claimed to be. Within a segment the ordering is the
/// weighted one.
///
/// `Fifo` gives up the oldest and reads nothing else.
/// `Lru` gives up the least recently accessed unpinned entry.
///
/// [`ReplacementSlru`] is a separate thing: a standalone segmented store with
/// its own capacity and hot/warm/cold lists, not the policy a tier selects by.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheReplacementPolicy {
    Fifo,
    Lru,
    Slru,
    #[default]
    WeightedHotnessLru,
}

impl CacheReplacementPolicy {
    /// The policy this name asks for, or `None` if no policy has it.
    ///
    /// The only list of names. [`Self::from_config_name`] is written in terms
    /// of this one, so a name cannot be accepted by a check and then resolve
    /// to something else -- which is the failure that matters, because it is
    /// silent.
    pub fn try_from_config_name(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("fifo") {
            Some(Self::Fifo)
        } else if value.eq_ignore_ascii_case("lru") {
            Some(Self::Lru)
        } else if value.eq_ignore_ascii_case("slru") {
            Some(Self::Slru)
        } else if value.eq_ignore_ascii_case("weightedhotnesslru") {
            Some(Self::WeightedHotnessLru)
        } else {
            None
        }
    }

    /// Every name a configuration may use, for saying so in an error.
    pub fn config_names() -> Vec<&'static str> {
        [Self::Fifo, Self::Lru, Self::Slru, Self::WeightedHotnessLru]
            .into_iter()
            .map(Self::as_config_name)
            .collect()
    }

    /// The policy this name asks for, falling back to the default.
    ///
    /// Kept infallible because a cache built from a configuration file should
    /// start rather than refuse. [`CacheOptions::validate`] is what says the
    /// name was not recognised.
    pub fn from_config_name(value: &str) -> Self {
        Self::try_from_config_name(value).unwrap_or_default()
    }

    pub fn as_config_name(self) -> &'static str {
        match self {
            Self::Fifo => "FIFO",
            Self::Lru => "LRU",
            Self::Slru => "SLRU",
            Self::WeightedHotnessLru => "WeightedHotnessLru",
        }
    }
}

pub type PolicyKey = String;

/// Queue transitions for the three-queue replacement policy. Queue heads
/// are newest, and eviction walks the cold, hot, then warm queues.
#[derive(Debug)]
pub struct ReplacementTwoQueue {
    hot: CacheKeyOrder,
    warm: CacheKeyOrder,
    cold: CacheKeyOrder,
    hot_percent: usize,
    warm_percent: usize,
    refresh_millis: u64,
    last_access_update: AHashMap<Arc<CacheKey>, u64>,
}

impl ReplacementTwoQueue {
    pub fn new(hot_percent: usize, cold_percent: usize) -> Option<Self> {
        let warm_percent = 100usize.checked_sub(hot_percent.checked_add(cold_percent)?)?;
        if hot_percent == 0 || (hot_percent < 100 && (cold_percent == 0 || warm_percent == 0)) {
            return None;
        }
        Some(Self {
            hot: CacheKeyOrder::new(),
            warm: CacheKeyOrder::new(),
            cold: CacheKeyOrder::new(),
            hot_percent,
            warm_percent,
            refresh_millis: 0,
            last_access_update: AHashMap::new(),
        })
    }

    pub fn insert(&mut self, key: CacheKey) -> bool {
        if self.hot.contains(&key) || self.warm.contains(&key) || self.cold.contains(&key) {
            return false;
        }
        self.insert_new_shared(Arc::new(key));
        true
    }

    /// Inserts a key after the resident map has established that it is new.
    fn insert_new_shared(&mut self, key: Arc<CacheKey>) {
        if self.refresh_millis != 0 {
            self.last_access_update.insert(key.clone(), CoarseClock::now_millis());
        }
        self.hot.push_back_if_absent_shared(key);
        self.rebalance();
    }

    /// Records an access after the caller has applied its refresh interval.
    pub fn record_access(&mut self, key: &CacheKey, rebalance_on_access: bool) -> bool {
        if self.hot.move_to_back(key) || self.warm.move_to_back(key) {
            return true;
        }
        let Some(shared) = self.cold.shared_handle(key) else {
            return false;
        };
        self.cold.remove(key);
        self.warm.push_back_if_absent_shared(shared);
        if rebalance_on_access {
            self.rebalance();
        }
        true
    }

    pub fn remove(&mut self, key: &CacheKey) -> bool {
        if !(self.hot.remove(key) || self.warm.remove(key) || self.cold.remove(key)) {
            return false;
        }
        self.last_access_update.remove(key);
        self.rebalance();
        true
    }

    pub fn eviction_order(&self) -> impl Iterator<Item = &CacheKey> {
        self.cold
            .iter()
            .chain(self.hot.iter())
            .chain(self.warm.iter())
    }

    fn clear(&mut self) {
        self.hot.clear();
        self.warm.clear();
        self.cold.clear();
        self.last_access_update.clear();
    }

    fn structure_bytes(&self) -> usize {
        self.hot.footprint_bytes().1
            + self.warm.footprint_bytes().1
            + self.cold.footprint_bytes().1
            + map_table_bytes(&self.last_access_update)
    }

    fn read_needs_refresh(&self, key: &CacheKey, now: u64) -> bool {
        if self.refresh_millis == 0 {
            return self.hot.contains(key) || self.warm.contains(key) || self.cold.contains(key);
        }
        self.last_access_update
            .get(key)
            .is_some_and(|last| now.saturating_sub(*last) >= self.refresh_millis)
    }

    fn record_read(&mut self, key: &CacheKey, now: u64) {
        if (self.refresh_millis == 0 || self.read_needs_refresh(key, now))
            && self.record_access(key, true)
            && self.refresh_millis != 0
        {
            if let Some(last) = self.last_access_update.get_mut(key) {
                *last = now;
            }
        }
    }

    fn rebalance(&mut self) {
        let total = self.hot.len() + self.warm.len() + self.cold.len();
        let warm_limit = total * self.warm_percent / 100;
        while self.warm.len() > warm_limit {
            self.cold.push_back_if_absent_shared(
                self.warm.pop_front_shared().expect("warm queue above limit"),
            );
        }
        let hot_limit = total * self.hot_percent / 100;
        while self.hot.len() > hot_limit {
            self.cold.push_back_if_absent_shared(
                self.hot.pop_front_shared().expect("hot queue above limit"),
            );
        }
    }
}

/// Tiny and Main queue transitions used by CacheLib's MMTinyLFU.
///
/// Frequencies come from MatrixCache's sketch. The caller chooses which
/// accesses to record and handles capacity pressure through eviction_order.
#[derive(Debug)]
pub struct ReplacementTinyLfu {
    tiny: CacheKeyOrder,
    // Main in TinyLFU, probation in W-TinyLFU.
    main: CacheKeyOrder,
    protection: Option<Box<TinyLfuProtection>>,
    tiny_percent: usize,
    newcomer_wins_on_tie: bool,
    frequency: TinyLfuFrequency,
    refresh_millis: u64,
    last_read_update: AHashMap<Arc<CacheKey>, u64>,
}

#[derive(Debug)]
struct TinyLfuProtection {
    order: CacheKeyOrder,
    percent: usize,
    frequency_threshold: u32,
}

impl ReplacementTinyLfu {
    pub fn new(entries: usize, tiny_percent: usize, newcomer_wins_on_tie: bool) -> Option<Self> {
        (1..=50).contains(&tiny_percent).then(|| Self {
            tiny: CacheKeyOrder::new(),
            main: CacheKeyOrder::new(),
            protection: None,
            tiny_percent,
            newcomer_wins_on_tie,
            frequency: TinyLfuFrequency::new(entries),
            refresh_millis: 0,
            last_read_update: AHashMap::new(),
        })
    }

    /// Enable W-TinyLFU's protected segment within the main cache.
    pub fn new_windowed(
        entries: usize,
        tiny_percent: usize,
        newcomer_wins_on_tie: bool,
        protection_percent: usize,
        frequency_threshold: u32,
    ) -> Option<Self> {
        if protection_percent > 100 {
            return None;
        }
        let mut policy = Self::new(entries, tiny_percent, newcomer_wins_on_tie)?;
        policy.protection = Some(Box::new(TinyLfuProtection {
            order: CacheKeyOrder::new(),
            percent: protection_percent,
            frequency_threshold,
        }));
        Some(policy)
    }

    pub fn insert(&mut self, key: CacheKey) -> bool {
        if self.contains(&key) {
            return false;
        }
        self.insert_new_shared(Arc::new(key));
        true
    }

    fn insert_new_shared(&mut self, key: Arc<CacheKey>) {
        self.frequency.record(&key);
        self.tiny.push_back_if_absent_shared(key);
        let residents = self.tiny.len() + self.main.len()
            + self.protection.as_ref().map_or(0, |segment| segment.order.len());
        let limit = residents * self.tiny_percent / 100;
        if self.tiny.len() > limit {
            let tail = self.tiny.pop_front_shared().expect("Tiny queue above limit");
            self.main.push_back_if_absent_shared(tail);
        } else if let (Some(tiny), Some(main)) = (self.tiny.front(), self.main.front()) {
            if self.admit_to_main(tiny, main) {
                let tiny = self.tiny.pop_front_shared().expect("Tiny tail");
                let main = self.main.pop_front_shared().expect("Main tail");
                self.main.push_back_if_absent_shared(tiny);
                self.tiny.push_front_absent_shared(main);
            } else {
                let main = self.main.pop_front_shared().expect("Main tail");
                self.main.push_back_if_absent_shared(main);
            }
        }
        self.frequency.grow_for_residents(residents);
    }

    fn contains(&self, key: &CacheKey) -> bool {
        self.tiny.contains(key) || self.main.contains(key)
            || self.protection.as_ref().is_some_and(|segment| segment.order.contains(key))
    }

    fn clear(&mut self) {
        self.tiny.clear();
        self.main.clear();
        if let Some(segment) = &mut self.protection {
            segment.order.clear();
        }
        self.last_read_update.clear();
    }

    fn structure_bytes(&self) -> usize {
        self.tiny.footprint_bytes().1 + self.main.footprint_bytes().1
            + self.protection.as_ref().map_or(0, |segment| {
                std::mem::size_of::<TinyLfuProtection>() + segment.order.footprint_bytes().1
            })
            + self.frequency.footprint_bytes()
            + map_table_bytes(&self.last_read_update)
    }

    fn read_needs_refresh(&self, key: &CacheKey, now: u64) -> bool {
        self.last_read_update.get(key)
            .map_or_else(|| self.contains(key), |last| now.saturating_sub(*last) >= self.refresh_millis)
    }

    fn resident_read_needs_refresh(&self, key: &CacheKey, now: u64) -> bool {
        self.refresh_millis == 0 || self.last_read_update.get(key)
            .is_none_or(|last| now.saturating_sub(*last) >= self.refresh_millis)
    }

    pub fn record_access(&mut self, key: &CacheKey) -> bool {
        self.record_access_at(key, CoarseClock::now_millis())
    }

    fn record_access_at(&mut self, key: &CacheKey, now: u64) -> bool {
        if self.refresh_millis != 0 && self.last_read_update.get(key)
            .is_some_and(|last| now.saturating_sub(*last) < self.refresh_millis)
        {
            return false;
        }
        if let Some(protection) = &mut self.protection {
            if let Some(&node) = self.main.index.get(key) {
                let previous = self.frequency.record_with_estimate::<true>(key);
                if previous > protection.frequency_threshold {
                    self.promote_to_protected(key);
                } else {
                    self.main.move_known_to_back(node);
                }
            } else if self.tiny.move_to_back(key) || protection.order.move_to_back(key) {
                self.frequency.record(key);
            } else {
                return false;
            }
        } else if self.main.move_to_back(key) || self.tiny.move_to_back(key) {
            self.frequency.record(key);
        } else {
            return false;
        }
        if self.refresh_millis != 0 {
            if let Some(last) = self.last_read_update.get_mut(key) {
                *last = now;
            } else if let Some(shared) = self.tiny.shared_handle(key)
                .or_else(|| self.main.shared_handle(key))
                .or_else(|| self.protection.as_ref()?.order.shared_handle(key))
            {
                self.last_read_update.insert(shared, now);
            }
        }
        true
    }

    fn promote_to_protected(&mut self, key: &CacheKey) {
        let segment = self.protection.as_mut().expect("protection enabled");
        let shared = self.main.remove_shared(key).expect("probation read");
        segment.order.push_back_if_absent_shared(shared);
        let limit = (segment.order.len() + self.main.len()) * segment.percent / 100;
        if segment.order.len() > limit {
            let tail = segment.order.pop_front_shared().expect("protected queue above limit");
            self.main.push_front_absent_shared(tail);
        }
    }

    pub fn remove(&mut self, key: &CacheKey) -> bool {
        self.last_read_update.remove(key);
        self.tiny.remove(key) || self.main.remove(key)
            || self.protection.as_mut().is_some_and(|segment| segment.order.remove(key))
    }

    pub fn eviction_order(&self) -> impl Iterator<Item = &CacheKey> {
        let mut tiny = self.tiny.iter().peekable();
        let mut main = self.main.iter().peekable();
        let mut protected = self.protection.iter().flat_map(|segment| segment.order.iter());
        std::iter::from_fn(move || match (tiny.peek(), main.peek()) {
            (Some(candidate), Some(resident)) if self.admit_to_main(candidate, resident) => {
                main.next()
            }
            (Some(_), _) => tiny.next(),
            (None, _) => main.next().or_else(|| protected.next()),
        })
    }

    fn admit_to_main(&self, tiny: &CacheKey, main: &CacheKey) -> bool {
        let tiny = self.frequency.estimate(tiny);
        let main = self.frequency.estimate(main);
        tiny > main || (self.newcomer_wins_on_tie && tiny == main)
    }
}

#[cfg(test)]
#[test]
fn tiny_lfu_keeps_new_entries_and_prefers_colder_eviction_candidates() {
    let mut queues = ReplacementTinyLfu::new(128, 50, false).unwrap();
    let hot = CacheKey::string(0, "hot");
    let cold = CacheKey::string(0, "cold");
    assert!(queues.insert(hot.clone()));
    for _ in 0..8 {
        assert!(queues.record_access(&hot));
    }
    assert!(queues.insert(cold.clone()));
    assert!(queues.tiny.contains(&cold));
    assert!(queues.main.contains(&hot));
    assert_eq!(queues.eviction_order().next(), Some(&cold));
    assert!(!queues.insert(cold.clone()));
    assert!(queues.remove(&cold));
    assert!(!queues.record_access(&cold));
    assert_eq!(queues.eviction_order().next(), Some(&hot));
}

#[cfg(test)]
#[test]
fn w_tiny_lfu_demotes_protected_overflow_to_the_probation_tail() {
    let keys: Vec<_> = ["a", "b", "c", "d"].iter()
        .map(|key| CacheKey::string(0, key)).collect();
    let mut queues = ReplacementTinyLfu::new_windowed(0, 1, true, 50, 3).unwrap();
    for key in &keys {
        assert!(queues.insert(key.clone()));
    }
    for key in &keys[..3] {
        for _ in 0..3 {
            assert!(queues.record_access(key));
        }
        assert!(!queues.protection.as_ref().unwrap().order.contains(key));
        assert!(queues.record_access(key));
        assert!(queues.protection.as_ref().unwrap().order.contains(key));
    }
    assert!(queues.eviction_order().eq([0, 3, 1, 2].map(|index| &keys[index])));
    assert!(queues.remove(&keys[1]));
    assert!(!queues.contains(&keys[1]));
}

#[cfg(test)]
#[test]
fn tiny_lfu_tie_setting_changes_window_membership() {
    let old = CacheKey::string(0, "old");
    let new = CacheKey::string(0, "new");
    for newcomer_wins in [false, true] {
        let mut queues = ReplacementTinyLfu::new(128, 50, newcomer_wins).unwrap();
        assert!(queues.insert(old.clone()));
        assert!(queues.insert(new.clone()));
        assert!(queues.tiny.contains(if newcomer_wins { &old } else { &new }));
        assert!(queues.main.contains(if newcomer_wins { &new } else { &old }));
    }
}

#[cfg(test)]
#[test]
fn tiny_lfu_frequency_ages_wide_counters_and_grows_at_double_capacity() {
    let key = CacheKey::string(0, "hot");
    let mut sketch = TinyLfuFrequency::new(0);
    let width = sketch.rows[0].len();
    for _ in 0..3199 {
        sketch.record(&key);
    }
    assert_eq!(sketch.estimate(&key), 3199);
    assert_eq!(sketch.record_with_estimate::<true>(&key), 3199);
    assert_eq!(sketch.estimate(&key), 1600);
    assert_eq!(sketch.window, 1600);
    sketch.grow_for_residents(199);
    assert_eq!(sketch.estimate(&key), 1600);
    sketch.grow_for_residents(200);
    assert_eq!(sketch.estimate(&key), 0);
    assert_eq!(sketch.window, 0);
    assert_eq!(sketch.max_window, 6400);
    assert_eq!(sketch.rows[0].len(), 2 * width);
}

#[cfg(test)]
#[test]
fn tiny_lfu_refresh_counts_the_first_read_and_the_boundary() {
    let key = CacheKey::string(0, "refresh");
    let mut queues = ReplacementTinyLfu::new(128, 20, true).unwrap();
    queues.refresh_millis = 100;
    assert!(!queues.read_needs_refresh(&key, 1));
    assert!(queues.insert(key.clone()));
    assert!(queues.record_access_at(&key, 1));
    assert_eq!(queues.frequency.estimate(&key), 2);
    assert!(!queues.record_access_at(&key, 100));
    assert_eq!(queues.frequency.estimate(&key), 2);
    assert!(queues.record_access_at(&key, 101));
    assert_eq!(queues.frequency.estimate(&key), 3);
    assert!(queues.remove(&key));
    assert!(queues.insert(key.clone()));
    assert!(queues.record_access_at(&key, 102));
    assert_eq!(queues.frequency.estimate(&key), 5);
}

#[cfg(test)]
#[test]
fn tiny_lfu_replays_cachelib_window_residency_trace() {
    for newcomer_wins in [false, true] {
        let mut queues = ReplacementTinyLfu::new(128, 20, newcomer_wins).unwrap();
        let hot: Vec<_> = (0..128)
            .map(|index| CacheKey::string(0, &format!("hot-{index}")))
            .collect();
        for key in &hot {
            assert!(queues.insert(key.clone()));
        }
        for _ in 0..8 {
            for key in &hot {
                assert!(queues.record_access(key));
            }
        }
        for index in 0..128 {
            let victim = queues.eviction_order().next().unwrap().clone();
            assert!(queues.remove(&victim));
            let key = CacheKey::string(0, &format!("scan-{index}"));
            assert!(queues.insert(key.clone()));
            assert!(queues.eviction_order().any(|resident| *resident == key));
            if let Some(hot_residents) = match index {
                0 => Some(127),
                25 | 127 => Some(103),
                _ => None,
            } {
                let actual = hot.iter()
                    .filter(|key| queues.tiny.contains(key) || queues.main.contains(key))
                    .count();
                assert_eq!(actual, hot_residents, "scan insertion {}", index + 1);
                assert_eq!(queues.eviction_order().count(), 128);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn two_queue_replays_reference_eviction_order() {
    let mut queues = ReplacementTwoQueue::new(35, 30).unwrap();
    let keys: Vec<_> = (0..7)
        .map(|index| CacheKey::string(0, &index.to_string()))
        .collect();
    for key in &keys[..6] {
        assert!(queues.insert(key.clone()));
    }
    for index in [4, 1, 2, 1, 3] {
        assert!(queues.record_access(&keys[index], true));
    }
    assert!(queues.insert(keys[6].clone()));
    assert!(queues
        .eviction_order()
        .eq([0, 2, 5, 4, 6, 1, 3].into_iter().map(|index| &keys[index])));
    assert!(queues.remove(&keys[4]));
    assert!(queues.remove(&keys[2]));
    assert!(queues
        .eviction_order()
        .eq([0, 5, 1, 6, 3].into_iter().map(|index| &keys[index])));
}

#[cfg(test)]
#[test]
fn two_queue_supports_hot_only_and_rejects_invalid_percentages() {
    for (hot, cold) in [(0, 30), (35, 0), (60, 40), (80, 30), (100, 1)] {
        assert!(ReplacementTwoQueue::new(hot, cold).is_none());
    }
    let mut queues = ReplacementTwoQueue::new(100, 0).unwrap();
    let first = CacheKey::string(0, "first");
    let second = CacheKey::string(0, "second");
    assert!(queues.insert(first.clone()));
    assert!(queues.insert(second.clone()));
    assert!(queues.record_access(&first, true));
    assert!(queues.eviction_order().eq([&second, &first]));
}

#[cfg(test)]
#[test]
fn two_queue_throttles_access_updates_from_the_last_move() {
    let mut queues = ReplacementTwoQueue::new(100, 0).unwrap();
    queues.refresh_millis = 10;
    let first = CacheKey::string(0, "first");
    let second = CacheKey::string(0, "second");
    assert!(queues.insert(first.clone()));
    assert!(queues.insert(second.clone()));
    let inserted_at = queues.last_access_update[&first];

    queues.record_read(&first, inserted_at + 9);
    assert!(queues.eviction_order().eq([&first, &second]));
    queues.record_read(&first, inserted_at + 10);
    assert!(queues.eviction_order().eq([&second, &first]));
    assert!(!queues.read_needs_refresh(&first, inserted_at + 19));
    assert!(queues.read_needs_refresh(&first, inserted_at + 20));
}

/// Sentinel for "no node" in the intrusive key lists below.
const KEY_LIST_NIL: u32 = u32::MAX;

/// One slot in a [`KeyArena`]. A node is linked into at most one [`KeyList`] at
/// a time and carries its key, so eviction can walk from a list end back into
/// the owning index.
#[derive(Debug, Clone)]
struct KeyListNode {
    key: Option<Arc<str>>,
    prev: u32,
    next: u32,
}

/// Backing storage for [`KeyList`]. Released slots are recycled, so a policy
/// that churns keys does not grow the arena without bound.
#[derive(Debug, Clone, Default)]
struct KeyArena {
    nodes: Vec<KeyListNode>,
    free: Vec<u32>,
}

/// An intrusive doubly-linked list of keys held in a [`KeyArena`].
///
/// Unlike a `VecDeque` of keys, this unlinks or re-fronts an arbitrary element
/// in O(1), which is what keeps policy lookups and deletes independent of how
/// many entries are cached. `used` is a byte counter for policies that budget
/// their lists by size; policies that only care about order leave it at zero.
#[derive(Debug, Clone)]
struct KeyList {
    head: u32,
    tail: u32,
    used: usize,
    len: usize,
}

impl KeyList {
    fn new() -> Self {
        Self {
            head: KEY_LIST_NIL,
            tail: KEY_LIST_NIL,
            used: 0,
            len: 0,
        }
    }

    fn clear(&mut self) {
        self.head = KEY_LIST_NIL;
        self.tail = KEY_LIST_NIL;
        self.used = 0;
        self.len = 0;
    }

    fn front(&self) -> Option<u32> {
        (self.head != KEY_LIST_NIL).then_some(self.head)
    }

    fn back(&self) -> Option<u32> {
        (self.tail != KEY_LIST_NIL).then_some(self.tail)
    }
}

impl Default for KeyList {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyArena {
    fn new() -> Self {
        Self::default()
    }

    fn alloc(&mut self, key: Arc<str>) -> u32 {
        if let Some(index) = self.free.pop() {
            let node = &mut self.nodes[index as usize];
            node.key = Some(key);
            node.prev = KEY_LIST_NIL;
            node.next = KEY_LIST_NIL;
            return index;
        }
        self.nodes.push(KeyListNode {
            key: Some(key),
            prev: KEY_LIST_NIL,
            next: KEY_LIST_NIL,
        });
        (self.nodes.len() - 1) as u32
    }

    fn release(&mut self, node: u32) {
        let slot = &mut self.nodes[node as usize];
        slot.key = None;
        slot.prev = KEY_LIST_NIL;
        slot.next = KEY_LIST_NIL;
        self.free.push(node);
    }

    fn key(&self, node: u32) -> &str {
        self.nodes[node as usize]
            .key
            .as_deref()
            .expect("linked key-list node has a key")
    }

    fn shared_key(&self, node: u32) -> Arc<str> {
        Arc::clone(
            self.nodes[node as usize]
                .key
                .as_ref()
                .expect("linked key-list node has a key"),
        )
    }

    fn clear(&mut self) {
        self.nodes.clear();
        self.free.clear();
    }

    fn link_front(&mut self, list: &mut KeyList, node: u32) {
        let old_head = list.head;
        self.nodes[node as usize].prev = KEY_LIST_NIL;
        self.nodes[node as usize].next = old_head;
        if old_head == KEY_LIST_NIL {
            list.tail = node;
        } else {
            self.nodes[old_head as usize].prev = node;
        }
        list.head = node;
        list.len = list.len.saturating_add(1);
    }

    fn link_back(&mut self, list: &mut KeyList, node: u32) {
        let old_tail = list.tail;
        self.nodes[node as usize].next = KEY_LIST_NIL;
        self.nodes[node as usize].prev = old_tail;
        if old_tail == KEY_LIST_NIL {
            list.head = node;
        } else {
            self.nodes[old_tail as usize].next = node;
        }
        list.tail = node;
        list.len = list.len.saturating_add(1);
    }

    fn unlink(&mut self, list: &mut KeyList, node: u32) {
        let prev = self.nodes[node as usize].prev;
        let next = self.nodes[node as usize].next;
        if prev == KEY_LIST_NIL {
            list.head = next;
        } else {
            self.nodes[prev as usize].next = next;
        }
        if next == KEY_LIST_NIL {
            list.tail = prev;
        } else {
            self.nodes[next as usize].prev = prev;
        }
        self.nodes[node as usize].prev = KEY_LIST_NIL;
        self.nodes[node as usize].next = KEY_LIST_NIL;
        list.len = list.len.saturating_sub(1);
    }

    /// Collect up to `size` keys walking from the tail toward the head.
    fn collect_from_tail(&self, list: &KeyList, size: usize) -> Vec<PolicyKey> {
        let mut collected = Vec::new();
        let mut cursor = list.tail;
        while cursor != KEY_LIST_NIL && collected.len() < size {
            collected.push(
                self.nodes[cursor as usize]
                    .key
                    .as_deref()
                    .expect("linked key-list node has a key")
                    .to_string(),
            );
            cursor = self.nodes[cursor as usize].prev;
        }
        collected
    }
}

#[derive(Debug, Clone)]
pub struct BaseLruList {
    capacity: usize,
    arena: KeyArena,
    list: KeyList,
    index: HashMap<Arc<str>, u32>,
}

impl BaseLruList {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            arena: KeyArena::new(),
            list: KeyList::new(),
            index: HashMap::new(),
        }
    }

    pub fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn size(&self) -> usize {
        self.index.len()
    }

    pub fn put(&mut self, key: PolicyKey) {
        if let Some(&node) = self.index.get(key.as_str()) {
            self.arena.unlink(&mut self.list, node);
            self.arena.link_front(&mut self.list, node);
            return;
        }
        let key: Arc<str> = Arc::from(key);
        let node = self.arena.alloc(Arc::clone(&key));
        self.arena.link_front(&mut self.list, node);
        self.index.insert(key, node);
    }

    pub fn get(&mut self, key: &str) -> bool {
        let Some(&node) = self.index.get(key) else {
            return false;
        };
        self.arena.unlink(&mut self.list, node);
        self.arena.link_front(&mut self.list, node);
        true
    }

    fn put_shared(&mut self, key: Arc<str>) {
        if self.get(&key) {
            return;
        }
        let node = self.arena.alloc(Arc::clone(&key));
        self.arena.link_front(&mut self.list, node);
        self.index.insert(key, node);
    }

    fn take_shared(&mut self, key: &str) -> Option<Arc<str>> {
        let (key, node) = self.index.remove_entry(key)?;
        self.arena.unlink(&mut self.list, node);
        self.arena.release(node);
        self.shrink_if_sparse();
        Some(key)
    }

    fn pop_back_shared(&mut self) -> Option<Arc<str>> {
        let node = self.list.back()?;
        let (key, _) = self.index.remove_entry(self.arena.key(node))
            .expect("linked key belongs to index");
        self.arena.unlink(&mut self.list, node);
        self.arena.release(node);
        self.shrink_if_sparse();
        Some(key)
    }

    fn shrink_if_sparse(&mut self) {
        let live = self.index.len();
        if self.arena.nodes.capacity() <= 64
            || live.saturating_mul(4) > self.arena.nodes.capacity()
        {
            return;
        }
        // Walk only live nodes, oldest first. No high-water-sized remapping
        // array is needed, and the existing shared keys keep their allocations.
        let mut rebuilt = Self::new(self.capacity);
        rebuilt.arena.nodes.reserve_exact(live);
        rebuilt.index.reserve(live);
        let mut cursor = self.list.tail;
        for _ in 0..live {
            let Some(node) = self.arena.nodes.get(cursor as usize) else { return };
            let Some(key) = &node.key else { return };
            if self.index.get(key.as_ref()) != Some(&cursor) {
                return;
            }
            rebuilt.put_shared(Arc::clone(key));
            cursor = node.prev;
        }
        // Refuse inconsistent chains rather than silently dropping entries.
        if cursor != KEY_LIST_NIL || rebuilt.size() != live {
            return;
        }
        *self = rebuilt;
    }

    pub fn delete(&mut self, key: &str) -> bool {
        self.take_shared(key).is_some()
    }

    pub fn get_tail(&self, size: usize) -> Vec<PolicyKey> {
        self.arena.collect_from_tail(&self.list, size)
    }

    pub fn evict(&mut self) -> Vec<PolicyKey> {
        let mut evicted = Vec::new();
        while self.index.len() > self.capacity {
            let popped = self.evict_one();
            if popped.is_empty() {
                break;
            }
            evicted.extend(popped);
        }
        evicted
    }

    pub fn evict_one(&mut self) -> Vec<PolicyKey> {
        self.pop_back_shared().map(|key| vec![key.to_string()]).unwrap_or_default()
    }

    pub fn reset(&mut self) {
        self.list.clear();
        self.arena.clear();
        self.index.clear();
        self.shrink_if_sparse();
    }
}

#[allow(non_snake_case)]
impl BaseLruList {
    pub fn SetCapacity(&mut self, capacity: usize) {
        self.set_capacity(capacity);
    }

    pub fn Capacity(&self) -> usize {
        self.capacity()
    }

    pub fn Size(&self) -> usize {
        self.size()
    }

    pub fn Put(&mut self, key: PolicyKey) {
        self.put(key);
    }

    pub fn Get(&mut self, key: &str) -> bool {
        self.get(key)
    }

    pub fn Delete(&mut self, key: &str) -> bool {
        self.delete(key)
    }

    pub fn GetTail(&self, size: usize) -> Vec<PolicyKey> {
        self.get_tail(size)
    }

    pub fn Evict(&mut self) -> Vec<PolicyKey> {
        self.evict()
    }

    pub fn EvictOne(&mut self) -> Vec<PolicyKey> {
        self.evict_one()
    }

    pub fn Reset(&mut self) {
        self.reset();
    }
}

impl Default for BaseLruList {
    fn default() -> Self {
        Self::new(0)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GhostLruPopResult {
    pub item: PolicyKey,
    pub is_ghost: bool,
}

#[derive(Debug, Clone)]
pub struct GhostLruList {
    data_list: BaseLruList,
    ghost_list: BaseLruList,
}

impl GhostLruList {
    pub fn new(capacity: usize) -> Self {
        Self {
            data_list: BaseLruList::new(capacity),
            ghost_list: BaseLruList::new(capacity),
        }
    }

    pub fn set_capacity(&mut self, capacity: usize) {
        self.data_list.set_capacity(capacity);
        self.ghost_list.set_capacity(capacity);
    }

    pub fn capacity(&self) -> usize {
        self.data_list.capacity()
    }

    pub fn ghost_capacity(&self) -> usize {
        self.ghost_list.capacity()
    }

    pub fn size(&self) -> usize {
        self.data_list.size()
    }

    pub fn ghost_size(&self) -> usize {
        self.ghost_list.size()
    }

    pub fn total_size(&self) -> usize {
        self.size().saturating_add(self.ghost_size())
    }

    pub fn put(&mut self, key: PolicyKey) {
        self.data_list.put(key);
    }

    pub fn put_ghost(&mut self, key: PolicyKey) {
        self.ghost_list.put(key);
    }

    pub fn get(&mut self, key: &str) -> bool {
        if self.data_list.get(key) {
            return true;
        }
        self.ghost_list.get(key);
        false
    }

    pub fn delete(&mut self, key: &str) -> bool {
        let deleted_data = self.data_list.delete(key);
        let deleted_ghost = self.ghost_list.delete(key);
        deleted_data || deleted_ghost
    }

    pub fn downgrade(&mut self) {
        if let Some(key) = self.data_list.pop_back_shared() {
            self.ghost_list.put_shared(key);
        }
    }

    pub fn evict_one_data(&mut self) -> Vec<PolicyKey> {
        self.data_list.evict_one()
    }

    pub fn evict_one_ghost(&mut self) -> Vec<PolicyKey> {
        self.ghost_list.evict_one()
    }

    pub fn get_data_tail(&self, size: usize) -> Vec<PolicyKey> {
        self.data_list.get_tail(size)
    }

    pub fn get_ghost_tail(&self, size: usize) -> Vec<PolicyKey> {
        self.ghost_list.get_tail(size)
    }

    pub fn evict(&mut self) -> Vec<PolicyKey> {
        self.ghost_list.evict();
        self.data_list.evict()
    }

    pub fn pop(&mut self, key: &str) -> GhostLruPopResult {
        if let Some((item, is_ghost)) = self.pop_shared(key) {
            return GhostLruPopResult { item: item.to_string(), is_ghost };
        }
        GhostLruPopResult::default()
    }

    fn pop_shared(&mut self, key: &str) -> Option<(Arc<str>, bool)> {
        self.data_list.take_shared(key).map(|item| (item, false))
            .or_else(|| self.ghost_list.take_shared(key).map(|item| (item, true)))
    }

    pub fn reset(&mut self) {
        self.data_list.reset();
        self.ghost_list.reset();
    }
}

#[allow(non_snake_case)]
impl GhostLruList {
    pub fn SetCapacity(&mut self, capacity: usize) {
        self.set_capacity(capacity);
    }

    pub fn Capacity(&self) -> usize {
        self.capacity()
    }

    pub fn GhostCapacity(&self) -> usize {
        self.ghost_capacity()
    }

    pub fn Size(&self) -> usize {
        self.size()
    }

    pub fn GhostSize(&self) -> usize {
        self.ghost_size()
    }

    pub fn TotalSize(&self) -> usize {
        self.total_size()
    }

    pub fn Put(&mut self, key: PolicyKey) {
        self.put(key);
    }

    pub fn PutGhost(&mut self, key: PolicyKey) {
        self.put_ghost(key);
    }

    pub fn Get(&mut self, key: &str) -> bool {
        self.get(key)
    }

    pub fn Delete(&mut self, key: &str) -> bool {
        self.delete(key)
    }

    pub fn Downgrade(&mut self) {
        self.downgrade();
    }

    pub fn EvictOneData(&mut self) -> Vec<PolicyKey> {
        self.evict_one_data()
    }

    pub fn EvictOneGhost(&mut self) -> Vec<PolicyKey> {
        self.evict_one_ghost()
    }

    pub fn GetDataTail(&self, size: usize) -> Vec<PolicyKey> {
        self.get_data_tail(size)
    }

    pub fn GetGhostTail(&self, size: usize) -> Vec<PolicyKey> {
        self.get_ghost_tail(size)
    }

    pub fn Evict(&mut self) -> Vec<PolicyKey> {
        self.evict()
    }

    pub fn Pop(&mut self, key: &str) -> GhostLruPopResult {
        self.pop(key)
    }

    pub fn Reset(&mut self) {
        self.reset();
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArcPopResult {
    pub item: PolicyKey,
    pub is_active: bool,
    pub is_ghost: bool,
}

#[derive(Default)]
struct SharedArcPopResult {
    item: Option<Arc<str>>,
    is_active: bool,
    is_ghost: bool,
}

#[derive(Debug, Clone)]
pub struct ArcList {
    capacity: usize,
    fetch_list: GhostLruList,
    active_list: GhostLruList,
}

impl ArcList {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            fetch_list: GhostLruList::new(capacity / 2),
            active_list: GhostLruList::new(capacity.saturating_sub(capacity / 2)),
        }
    }

    pub fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
    }

    pub fn size(&self) -> usize {
        self.fetch_list
            .size()
            .saturating_add(self.active_list.size())
    }

    pub fn ghost_size(&self) -> usize {
        self.fetch_list
            .ghost_size()
            .saturating_add(self.active_list.ghost_size())
    }

    pub fn total_size(&self) -> usize {
        self.size().saturating_add(self.ghost_size())
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn fetch_capacity(&self) -> usize {
        self.fetch_list.capacity()
    }

    pub fn active_capacity(&self) -> usize {
        self.active_list.capacity()
    }

    pub fn data_full(&self) -> bool {
        self.size() >= self.capacity()
    }

    pub fn reset(&mut self) {
        self.fetch_list.reset();
        self.active_list.reset();
    }

    pub fn put(&mut self, key: PolicyKey) {
        if !self.refresh_active(&key) {
            self.access(std::borrow::Cow::Owned(key));
        }
    }

    pub fn get(&mut self, key: &str) -> bool {
        self.refresh_active(key) || self.access(std::borrow::Cow::Borrowed(key))
    }

    pub fn evict(&mut self) -> Vec<PolicyKey> {
        let mut evicted = self.fetch_list.evict();
        evicted.extend(self.active_list.evict());
        evicted
    }

    pub fn delete(&mut self, key: &str) -> bool {
        self.fetch_list.delete(key) || self.active_list.delete(key)
    }

    pub fn get_active_data_tail(&self, size: usize) -> Vec<PolicyKey> {
        self.active_list.get_data_tail(size)
    }

    pub fn get_fetch_data_tail(&self, size: usize) -> Vec<PolicyKey> {
        self.fetch_list.get_data_tail(size)
    }

    pub fn get_active_ghost_tail(&self, size: usize) -> Vec<PolicyKey> {
        self.active_list.get_ghost_tail(size)
    }

    pub fn get_fetch_ghost_tail(&self, size: usize) -> Vec<PolicyKey> {
        self.fetch_list.get_ghost_tail(size)
    }

    fn refresh_active(&mut self, key: &str) -> bool {
        // Active hits only change recency. Keep their key allocation and node.
        // Empty keys retain the existing absent-item sentinel behavior.
        !key.is_empty() && self.active_list.data_list.get(key)
    }

    fn access(&mut self, key: std::borrow::Cow<'_, str>) -> bool {
        let result = self.pop(&key);
        let Some(shared) = result.item else {
            if self.fetch_list.total_size() >= self.capacity() {
                if self.fetch_list.size() < self.capacity() {
                    drop(self.fetch_list.ghost_list.pop_back_shared());
                    self.replace(false);
                } else {
                    drop(self.fetch_list.data_list.pop_back_shared());
                }
            } else if self.total_size() >= self.capacity() {
                if self.total_size() >= self.capacity().saturating_mul(2) {
                    drop(self.active_list.ghost_list.pop_back_shared());
                }
                self.replace(false);
            }
            self.fetch_list.put(key.into_owned());
            return false;
        };
        if result.is_ghost {
            if result.is_active {
                let c = self.capacity();
                let mut p = self.fetch_list.capacity();
                let b1 = self.fetch_list.ghost_size();
                let b2 = self.active_list.ghost_size().saturating_add(1);
                let delta = std::cmp::max(1, b1 / b2.max(1));
                p = p.saturating_sub(delta);
                self.fetch_list.set_capacity(p);
                self.active_list.set_capacity(c.saturating_sub(p));
                self.replace(true);
                self.active_list.data_list.put_shared(shared);
            } else {
                let c = self.capacity();
                let mut p = self.fetch_list.capacity();
                let b1 = self.fetch_list.ghost_size().saturating_add(1);
                let b2 = self.active_list.ghost_size();
                let delta = std::cmp::max(1, b2 / b1.max(1));
                p = std::cmp::min(p.saturating_add(delta), c);
                self.fetch_list.set_capacity(p);
                self.active_list.set_capacity(c.saturating_sub(p));
                self.replace(false);
                self.active_list.data_list.put_shared(shared);
            }
            false
        } else {
            self.active_list.data_list.put_shared(shared);
            true
        }
    }

    fn replace(&mut self, key_in_active_ghost: bool) {
        if self.fetch_list.size() != 0
            && (self.fetch_list.size() > self.fetch_list.capacity()
                || (key_in_active_ghost && self.fetch_list.size() == self.fetch_list.capacity()))
        {
            self.fetch_list.downgrade();
        } else {
            self.active_list.downgrade();
        }
    }

    fn pop(&mut self, key: &str) -> SharedArcPopResult {
        let fetch = self.fetch_list.pop_shared(key).filter(|(item, _)| !item.is_empty());
        if let Some((item, is_ghost)) = fetch {
            return SharedArcPopResult {
                item: Some(item),
                is_active: false,
                is_ghost,
            };
        }
        let active = self.active_list.pop_shared(key).filter(|(item, _)| !item.is_empty());
        if let Some((item, is_ghost)) = active {
            return SharedArcPopResult {
                item: Some(item),
                is_active: true,
                is_ghost,
            };
        }
        SharedArcPopResult::default()
    }
}

#[allow(non_snake_case)]
impl ArcList {
    pub fn SetCapacity(&mut self, capacity: usize) {
        self.set_capacity(capacity);
    }

    pub fn Size(&self) -> usize {
        self.size()
    }

    pub fn GhostSize(&self) -> usize {
        self.ghost_size()
    }

    pub fn TotalSize(&self) -> usize {
        self.total_size()
    }

    pub fn Capacity(&self) -> usize {
        self.capacity()
    }

    pub fn FetchCapacity(&self) -> usize {
        self.fetch_capacity()
    }

    pub fn ActiveCapacity(&self) -> usize {
        self.active_capacity()
    }

    pub fn DataFull(&self) -> bool {
        self.data_full()
    }

    pub fn Reset(&mut self) {
        self.reset();
    }

    pub fn Put(&mut self, key: PolicyKey) {
        self.put(key);
    }

    pub fn Get(&mut self, key: &str) -> bool {
        self.get(key)
    }

    pub fn Evict(&mut self) -> Vec<PolicyKey> {
        self.evict()
    }

    pub fn Delete(&mut self, key: &str) -> bool {
        self.delete(key)
    }

    pub fn GetActiveDataTail(&self, size: usize) -> Vec<PolicyKey> {
        self.get_active_data_tail(size)
    }

    pub fn GetFetchDataTail(&self, size: usize) -> Vec<PolicyKey> {
        self.get_fetch_data_tail(size)
    }

    pub fn GetActiveGhostTail(&self, size: usize) -> Vec<PolicyKey> {
        self.get_active_ghost_tail(size)
    }

    pub fn GetFetchGhostTail(&self, size: usize) -> Vec<PolicyKey> {
        self.get_fetch_ghost_tail(size)
    }
}

#[derive(Debug, Clone)]
pub struct ReplacementArc {
    item_capacity: usize,
    initialized: bool,
    arc_list: ArcList,
}

impl ReplacementArc {
    pub fn new(item_capacity: usize) -> Self {
        Self {
            item_capacity,
            initialized: false,
            arc_list: ArcList::new(item_capacity),
        }
    }

    pub fn init(&mut self) -> Result<(), CacheError> {
        self.initialized = true;
        self.arc_list.set_capacity(self.item_capacity);
        Ok(())
    }

    /// Drop every tracked key and put this policy back in the uninitialized
    /// state.
    ///
    /// Unlike the Fifo and SLRU policies, resetting this one *does* require
    /// another `init()` before it will accept keys. That asymmetry is
    /// intentional and load-bearing for callers that drive the adaptive
    /// lists directly; do not "harmonize" it away.
    /// Clear every tracked key and mark the policy uninitialized.
    ///
    /// This policy's reset clears the flag; [`ReplacementSlru`]'s and
    /// [`ReplacementFifo`]'s do not. The asymmetry is deliberate; do not
    /// harmonize it away.
    ///
    /// Note what it does **not** mean here. Unlike those two, this policy's
    /// [`put`](Self::put), [`get`](Self::get) and [`delete`](Self::delete) never
    /// consult the flag, so an "uninitialized" `ReplacementArc` keeps working
    /// normally. [`is_initialized`](Self::is_initialized) reports lifecycle
    /// state on this policy, not whether a `put` will land.
    pub fn reset(&mut self) -> Result<(), CacheError> {
        self.initialized = false;
        self.arc_list.reset();
        Ok(())
    }

    pub fn item_capacity(&self) -> usize {
        self.item_capacity
    }

    pub fn set_item_capacity(&mut self, new_item_capacity: usize) {
        self.item_capacity = new_item_capacity;
        self.arc_list.set_capacity(self.item_capacity);
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    pub fn put(&mut self, key: PolicyKey) {
        if !key.is_empty() {
            self.arc_list.put(key);
        }
    }

    pub fn get(&mut self, key: &str) -> bool {
        self.arc_list.get(key)
    }

    pub fn delete(&mut self, key: &str) -> bool {
        self.arc_list.delete(key)
    }

    pub fn get_active_tail(&self, size: usize) -> Vec<PolicyKey> {
        self.arc_list.get_active_data_tail(size)
    }

    pub fn get_fetch_tail(&self, size: usize) -> Vec<PolicyKey> {
        self.arc_list.get_fetch_data_tail(size)
    }
}

#[allow(non_snake_case)]
impl ReplacementArc {
    pub fn Init(&mut self) -> Result<(), CacheError> {
        self.init()
    }

    pub fn Reset(&mut self) -> Result<(), CacheError> {
        self.reset()
    }

    pub fn GetItemCapacity(&self) -> usize {
        self.item_capacity()
    }

    pub fn SetItemCapacity(&mut self, new_item_capacity: usize) {
        self.set_item_capacity(new_item_capacity);
    }

    pub fn Put(&mut self, key: PolicyKey) {
        self.put(key);
    }

    pub fn Get(&mut self, key: &str) -> bool {
        self.get(key)
    }

    pub fn Delete(&mut self, key: &str) -> bool {
        self.delete(key)
    }

    pub fn GetActiveTail(&self, size: usize) -> Vec<PolicyKey> {
        self.get_active_tail(size)
    }

    pub fn GetFetchTail(&self, size: usize) -> Vec<PolicyKey> {
        self.get_fetch_tail(size)
    }
}

pub const BUFFER_INIT: u16 = 4;
pub const BUFFER_FETCHED: u16 = 8;
pub const BUFFER_ACTIVE: u16 = 16;

pub const HOT_LRU: u16 = 0;
pub const WARM_LRU: u16 = 1;
pub const COLD_LRU: u16 = 2;
pub const INVALID_LRU: u16 = u16::MAX;

type MemEvictionHandler = Arc<dyn Fn(CacheBuffer) + Send + Sync>;

fn cache_buffer_space(buffer: &CacheBuffer) -> usize {
    buffer.key().len().saturating_add(buffer.resident_payload_bytes())
}

fn clone_cache_buffer(buffer: &CacheBuffer) -> CacheBuffer {
    buffer.clone_detached()
}

#[cfg(test)]
#[test]
fn slab_cache_buffer_survives_key_eviction_without_copying() {
    let bytes = SlabSizeClasses::SLAB_BYTES;
    let classes = SlabSizeClasses::generate(72, bytes, 1.25, false).unwrap();
    let arena = SlabArena::new(bytes);
    let donor = arena.add_pool("donor", bytes, classes.clone()).unwrap();
    let receiver = arena.add_pool("receiver", 0, classes).unwrap();
    let slab = arena.allocate(donor, bytes, b"payload").unwrap();
    let pointer = slab.as_slice().as_ptr();
    let mut fifo = ReplacementFifo::new(bytes + "entry".len());
    fifo.init().unwrap();
    assert!(fifo.put(CacheBuffer::from_slab("entry", slab)).is_empty());
    assert_eq!(fifo.used_space(), bytes + "entry".len());
    let held = fifo.get("entry").unwrap();
    assert_eq!(held.data_ptr(), pointer);
    let mut replacement = CacheBuffer::new(b"next".to_vec());
    replacement.set_key("other");
    let evicted = fifo.put(replacement);
    assert_eq!(evicted.len(), 1);
    assert_eq!(evicted[0].key(), "entry");
    drop(evicted);
    assert!(fifo.get("entry").is_none());
    assert_eq!(fifo.used_space(), "other".len() + b"next".len());
    assert_eq!(held.data(), b"payload");
    assert!(arena.transfer(donor, receiver, bytes).unwrap());
    assert!(matches!(arena.allocate(receiver, bytes, b"blocked"), Err(CacheError::CapacityExceeded)));
    drop(held);
    assert!(arena.allocate(receiver, bytes, b"ready").is_ok());
}

#[cfg(test)]
#[test]
fn slab_cache_buffer_uses_slot_capacity_in_a_segmented_policy() {
    let bytes = SlabSizeClasses::SLAB_BYTES;
    let classes = SlabSizeClasses::generate(72, bytes, 1.25, false).unwrap();
    let arena = SlabArena::new(bytes);
    let pool = arena.add_pool("slru", bytes, classes).unwrap();
    let slab = arena.allocate(pool, 128, b"payload").unwrap();
    let pointer = slab.as_slice().as_ptr();
    let slot_bytes = slab.slot_bytes();
    let mut slru = ReplacementSlru::with_num_segments(bytes, 1);
    slru.init().unwrap();
    assert!(slru.put(CacheBuffer::from_slab("entry", slab)).is_empty());
    assert_eq!(slru.used_space(), "entry".len() + slot_bytes);
    let buffer = slru.get("entry").unwrap();
    assert_eq!(buffer.data_ptr(), pointer);
    assert_eq!(buffer.data(), b"payload");
    drop(slru.delete("entry").unwrap());
    assert_eq!(slru.used_space(), 0);
    assert_eq!(buffer.data(), b"payload");
}

#[cfg(test)]
#[test]
fn slab_cache_buffer_byte_subslice_retains_its_slot_without_copying() {
    let bytes = SlabSizeClasses::SLAB_BYTES;
    let classes = SlabSizeClasses::generate(72, bytes, 1.25, false).unwrap();
    let arena = SlabArena::new(bytes);
    let pool = arena.add_pool("pool", bytes, classes).unwrap();
    let allocation = arena.allocate(pool, bytes, b"retained").unwrap();
    let pointer = allocation.as_slice().as_ptr();
    let value = CacheBuffer::from_slab("key", allocation).into_bytes();
    assert_eq!(value.as_ptr(), pointer);
    let slice = value.slice(1..4);
    drop(value);
    assert_eq!(&slice[..], b"eta");
    assert!(arena.allocate(pool, bytes, b"blocked").is_err());
    drop(slice);
    assert_eq!(arena.allocate(pool, bytes, b"released").unwrap().as_slice().as_ptr(), pointer);
}

#[cfg(test)]
#[test]
fn fifo_releases_draining_slab_entries_but_preserves_detached_handles() {
    let bytes = SlabSizeClasses::SLAB_BYTES;
    let classes = SlabSizeClasses::generate(72, bytes, 1.25, false).unwrap();
    let arena = SlabArena::new(bytes);
    let donor = arena.add_pool("donor", bytes, classes.clone()).unwrap();
    let receiver = arena.add_pool("receiver", 0, classes).unwrap();
    let mut fifo = ReplacementFifo::new(bytes);
    fifo.init().unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    fifo.register_mem_eviction_handler(move |buffer| {
        assert_eq!(buffer.key(), "victim");
        seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
    fifo.put(CacheBuffer::from_slab("victim", arena.allocate(donor, 72, b"held").unwrap()));
    let held = fifo.get("victim").unwrap();
    assert!(arena.transfer(donor, receiver, bytes).unwrap());
    assert_eq!(fifo.evict_draining_slab_entries(), 1);
    assert_eq!(fifo.evict_draining_slab_entries(), 0);
    assert_eq!(fifo.used_space(), 0);
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(held.data(), b"held");
    assert!(arena.allocate(receiver, 72, b"still held").is_err());
    drop(held);
    assert!(arena.allocate(receiver, 72, b"released").is_ok());
}

#[cfg(test)]
#[test]
fn segmented_slab_maintenance_releases_only_the_draining_class() {
    let bytes = SlabSizeClasses::SLAB_BYTES;
    let classes = SlabSizeClasses::generate(72, bytes, 1.25, false).unwrap();
    let arena = SlabArena::new(bytes);
    let pool = arena.add_pool("pool", bytes, classes).unwrap();
    arena.set_pool_class_rebalancing(pool, true).unwrap();
    let slru = ConcurrentReplacementSlru::with_num_segments(bytes, 2);
    slru.init().unwrap();
    slru.put(CacheBuffer::from_slab("victim", arena.allocate(pool, 72, b"small").unwrap()));
    let mut heap = CacheBuffer::new(b"keep".to_vec());
    heap.set_key("other");
    slru.put(heap);
    assert!(arena.allocate(pool, 4096, b"large").is_err());
    assert_eq!(slru.evict_draining_slab_entries(), 1);
    assert!(slru.get("victim").is_none());
    assert_eq!(slru.get("other").unwrap().data(), b"keep");
    assert!(arena.allocate(pool, 4096, b"available").is_ok());
}

#[cfg(test)]
#[test]
fn slab_rebalance_worker_drains_its_arena_without_releasing_held_slots() {
    use std::time::{Duration, Instant};

    let bytes = SlabSizeClasses::SLAB_BYTES;
    let classes = SlabSizeClasses::generate(72, bytes, 1.25, false).unwrap();
    let arena = Arc::new(SlabArena::new(bytes));
    let other = Arc::new(SlabArena::new(bytes));
    let target = arena.add_pool("target", bytes, classes.clone()).unwrap();
    let unrelated = other.add_pool("unrelated", bytes, classes).unwrap();
    arena.set_pool_class_rebalancing(target, true).unwrap();
    other.set_pool_class_rebalancing(unrelated, true).unwrap();
    let policy = Arc::new(ConcurrentReplacementSlru::with_num_segments(bytes, 2));
    policy.init().unwrap();
    policy.put(CacheBuffer::from_slab("victim", arena.allocate(target, 72, b"held").unwrap()));
    policy.put(CacheBuffer::from_slab("other", other.allocate(unrelated, 72, b"other").unwrap()));
    let held = policy.get("victim").unwrap();
    assert!(arena.allocate(target, 4096, b"large").is_err());
    assert!(other.allocate(unrelated, 4096, b"large").is_err());
    let worker = policy.start_slab_rebalance_worker(&arena, Duration::from_millis(1)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while policy.peek("victim").is_some() {
        assert!(Instant::now() < deadline, "maintenance did not evict the donor entry");
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(worker);
    assert_eq!(policy.peek("other").unwrap().data(), b"other");
    assert_eq!(held.data(), b"held");
    assert!(arena.allocate(target, 4096, b"blocked").is_err());
    drop(held);
    assert!(arena.allocate(target, 4096, b"released").is_ok());
}

#[derive(Debug, Clone)]
pub struct ReplacementPolicyBase {
    capacity: usize,
    used: usize,
    initialized: bool,
}

impl ReplacementPolicyBase {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "replacement policy capacity must be positive");
        Self {
            capacity,
            used: 0,
            initialized: false,
        }
    }

    pub fn init(&mut self) -> Result<(), CacheError> {
        self.initialized = true;
        Ok(())
    }

    pub fn reset(&mut self) -> Result<(), CacheError> {
        self.used = 0;
        self.initialized = false;
        Ok(())
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn set_capacity(&mut self, capacity: usize) {
        assert!(capacity > 0, "replacement policy capacity must be positive");
        self.capacity = capacity;
    }

    pub fn used_space(&self) -> usize {
        self.used
    }

    pub fn free_space(&self) -> usize {
        self.capacity.saturating_sub(self.used)
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }
}

#[allow(non_snake_case)]
impl ReplacementPolicyBase {
    pub fn Init(&mut self) -> Result<(), CacheError> {
        self.init()
    }

    pub fn Reset(&mut self) -> Result<(), CacheError> {
        self.reset()
    }

    pub fn GetCapacity(&self) -> usize {
        self.capacity()
    }

    pub fn SetCapacity(&mut self, capacity: usize) {
        self.set_capacity(capacity);
    }

    pub fn GetUsedSpace(&self) -> usize {
        self.used_space()
    }

    pub fn GetFreeSpace(&self) -> usize {
        self.free_space()
    }
}

pub type ReplacementPolicy = ReplacementPolicyBase;

#[derive(Debug)]
struct FifoEntry {
    buffer: CacheBuffer,
    node: u32,
}

pub struct ReplacementFifo {
    base: ReplacementPolicyBase,
    index: HashMap<Arc<str>, FifoEntry>,
    arena: KeyArena,
    queue: KeyList,
    mem_eviction_func: Option<MemEvictionHandler>,
}

impl ReplacementFifo {
    /// Evict entries on slabs marked for pool transfer or class reassignment.
    /// Detached handles continue to own their slots until they are dropped.
    pub fn evict_draining_slab_entries(&mut self) -> usize {
        let keys: Vec<_> = self.index.iter()
            .filter(|(_, entry)| entry.buffer.is_on_draining_slab())
            .map(|(key, _)| Arc::clone(key))
            .collect();
        let mut evicted = 0;
        for key in keys {
            if let Some(buffer) = self.delete(&key) {
                evicted += 1;
                if let Some(handler) = &self.mem_eviction_func {
                    handler(buffer);
                }
            }
        }
        evicted
    }

    pub fn new(capacity: usize) -> Self {
        Self {
            base: ReplacementPolicyBase::new(capacity),
            index: HashMap::new(),
            arena: KeyArena::new(),
            queue: KeyList::new(),
            mem_eviction_func: None,
        }
    }

    pub fn init(&mut self) -> Result<(), CacheError> {
        self.base.init()
    }

    /// Drop every tracked buffer and return the policy to an empty state.
    ///
    /// A successful reset leaves the policy *initialized and usable*: it
    /// empties the index, not the policy's lifecycle. Clearing the
    /// initialized flag here would make every later `put` return "no
    /// evictions" while silently discarding the buffer, turning a reset
    /// cache into a black hole that never reports an error.
    pub fn reset(&mut self) -> Result<(), CacheError> {
        self.index.clear();
        self.queue.clear();
        self.arena.clear();
        self.base.used = 0;
        Ok(())
    }

    /// Track `buffer`, evicting from the front of the queue if that pushes the
    /// policy over capacity.
    ///
    /// Overwriting a key that is already tracked keeps its original queue
    /// position: first-in-first-out orders by when a key first entered the
    /// cache, not by when it was last written. Only the byte accounting moves.
    /// # Lifecycle
    ///
    /// A policy from `new` is **not initialized**, and an uninitialized policy
    /// discards what it is given: this returns an empty vector and the buffer is
    /// dropped, with no error. Call [`init`](Self::init) first.
    /// `is_initialized` on the policy base is the only way to tell.
    pub fn put(&mut self, buffer: CacheBuffer) -> Vec<CacheBuffer> {
        if !self.base.initialized {
            return Vec::new();
        }
        let key = buffer.shared_key();
        if key.is_empty() {
            return Vec::new();
        }
        let space = cache_buffer_space(&buffer);
        if let Some(entry) = self.index.get_mut(key.as_ref()) {
            let old_space = cache_buffer_space(&entry.buffer);
            entry.buffer = buffer;
            self.base.used = self
                .base
                .used
                .saturating_sub(old_space)
                .saturating_add(space);
        } else {
            let node = self.arena.alloc(Arc::clone(&key));
            self.arena.link_back(&mut self.queue, node);
            self.base.used = self.base.used.saturating_add(space);
            self.index.insert(key, FifoEntry { buffer, node });
        }
        self.evict_to_capacity()
    }

    pub fn update_cache_buffer(
        &mut self,
        key: &str,
        old_data: &[u8],
        buffer: CacheBuffer,
    ) -> Result<(), CacheError> {
        if buffer.key() != key {
            return Err(CacheError::ReplaceMismatch);
        }
        let entry = self.index.get_mut(key).ok_or(CacheError::NotFound)?;
        if entry.buffer.data() != old_data {
            return Err(CacheError::ReplaceMismatch);
        }
        let old_space = cache_buffer_space(&entry.buffer);
        let new_space = cache_buffer_space(&buffer);
        entry.buffer = buffer;
        self.base.used = self
            .base
            .used
            .saturating_sub(old_space)
            .saturating_add(new_space);
        let _ = self.evict_to_capacity();
        Ok(())
    }

    /// A read never changes eviction order under this policy, so `get` and
    /// `peek` are the same lookup.
    pub fn get(&self, key: &str) -> Option<CacheBuffer> {
        self.index
            .get(key)
            .map(|entry| clone_cache_buffer(&entry.buffer))
    }

    pub fn peek(&self, key: &str) -> Option<CacheBuffer> {
        self.get(key)
    }

    pub fn delete(&mut self, key: &str) -> Option<CacheBuffer> {
        let entry = self.index.remove(key)?;
        self.base.used = self
            .base
            .used
            .saturating_sub(cache_buffer_space(&entry.buffer));
        self.arena.unlink(&mut self.queue, entry.node);
        self.arena.release(entry.node);
        Some(entry.buffer)
    }

    pub fn capacity(&self) -> usize {
        self.base.capacity()
    }

    pub fn set_capacity(&mut self, capacity: usize) {
        self.base.set_capacity(capacity);
        let _ = self.evict_to_capacity();
    }

    pub fn used_space(&self) -> usize {
        self.base.used_space()
    }

    pub fn free_space(&self) -> usize {
        self.base.free_space()
    }

    pub fn item_count(&self) -> usize {
        self.index.len()
    }

    /// Entries currently queued. Equal to [`ReplacementFifo::item_count`];
    /// the queue holds no tombstones for deleted keys.
    pub fn queue_len(&self) -> usize {
        self.queue.len
    }

    pub fn register_mem_eviction_handler<F>(&mut self, func: F)
    where
        F: Fn(CacheBuffer) + Send + Sync + 'static,
    {
        self.mem_eviction_func = Some(Arc::new(func));
    }

    fn evict_to_capacity(&mut self) -> Vec<CacheBuffer> {
        let mut evicted = Vec::new();
        while self.base.used > self.base.capacity {
            let Some(node) = self.queue.front() else {
                break;
            };
            let key = self.arena.key(node).to_string();
            self.arena.unlink(&mut self.queue, node);
            self.arena.release(node);
            let Some(entry) = self.index.remove(key.as_str()) else {
                continue;
            };
            self.base.used = self
                .base
                .used
                .saturating_sub(cache_buffer_space(&entry.buffer));
            if let Some(handler) = &self.mem_eviction_func {
                handler(clone_cache_buffer(&entry.buffer));
            }
            evicted.push(entry.buffer);
        }
        evicted
    }
}

#[allow(non_snake_case)]
impl ReplacementFifo {
    pub fn Init(&mut self) -> Result<(), CacheError> {
        self.init()
    }

    pub fn Reset(&mut self) -> Result<(), CacheError> {
        self.reset()
    }

    pub fn Put(&mut self, buffer: CacheBuffer) -> Vec<CacheBuffer> {
        self.put(buffer)
    }

    pub fn UpdateCacheBuffer(
        &mut self,
        key: &str,
        old_data: &[u8],
        buffer: CacheBuffer,
    ) -> Result<(), CacheError> {
        self.update_cache_buffer(key, old_data, buffer)
    }

    pub fn Get(&self, key: &str) -> Option<CacheBuffer> {
        self.get(key)
    }

    pub fn Peek(&self, key: &str) -> Option<CacheBuffer> {
        self.peek(key)
    }

    pub fn Delete(&mut self, key: &str) -> Option<CacheBuffer> {
        self.delete(key)
    }

    pub fn GetCapacity(&self) -> usize {
        self.capacity()
    }

    pub fn SetCapacity(&mut self, capacity: usize) {
        self.set_capacity(capacity);
    }

    pub fn GetUsedSpace(&self) -> usize {
        self.used_space()
    }

    pub fn GetFreeSpace(&self) -> usize {
        self.free_space()
    }

    pub fn GetItemNum(&self) -> usize {
        self.item_count()
    }

    pub fn RegisterMemEvictionHandler<F>(&mut self, func: F)
    where
        F: Fn(CacheBuffer) + Send + Sync + 'static,
    {
        self.register_mem_eviction_handler(func);
    }
}

/// Default number of hash-partitioned SLRU segments.
pub const SLRU_DEFAULT_NUM_SEGMENTS: usize = 256;
/// Share of a segment byte budget the hot list is allowed to hold, in percent.
pub const SLRU_DEFAULT_HOT_LRU_PCT: u32 = 20;
/// Share of a segment byte budget the warm list is allowed to hold, in percent.
pub const SLRU_DEFAULT_WARM_LRU_PCT: u32 = 40;

const SLRU_LIST_COUNT: usize = 3;
/// Upper bound on the configurable segment count, so that rounding the request
/// up to a power of two can never overflow.
const SLRU_MAX_NUM_SEGMENTS: usize = 1 << 20;

/// Resolve the effective segment count: the request is rounded up to a power of
/// two so that segment selection can mask instead of divide, and a capacity
/// smaller than the segment count collapses to a single segment (otherwise each
/// segment would get a zero byte budget and evict every insert immediately).
fn resolve_slru_num_segments(capacity: usize, requested: usize) -> usize {
    let requested = requested.clamp(1, SLRU_MAX_NUM_SEGMENTS).next_power_of_two();
    if capacity < requested {
        1
    } else {
        requested
    }
}

#[derive(Debug)]
struct SlruEntry {
    buffer: CacheBuffer,
    flag: u16,
    lru: u16,
    segment: u32,
    node: u32,
}

/// A hash-partitioned shard: three Lru lists plus the shard byte accounting.
#[derive(Debug)]
struct SlruSegment {
    lists: [KeyList; SLRU_LIST_COUNT],
    used: usize,
}

impl SlruSegment {
    fn new() -> Self {
        Self {
            lists: [KeyList::new(), KeyList::new(), KeyList::new()],
            used: 0,
        }
    }
}

/// What the tail of a list should become, decided while the index entry is
/// borrowed and applied afterwards against the lists.
enum SlruTailAction {
    /// The list node has no index entry left; drop the node.
    Orphan,
    /// Move the node to the front of `.0`, whose payload occupies `.1` bytes.
    MoveTo(u16, usize),
    /// Evict the entry outright.
    Evict,
}

/// Outcome of one background-maintainer step over a cold list tail.
///
/// The eviction payload stays inline to avoid allocating on every maintenance
/// eviction.
#[allow(clippy::large_enum_variant)]
enum SlruMaintainerStep {
    /// Nothing left to do in this list.
    Stop,
    /// The tail was reshuffled into another list.
    Moved,
    /// The tail was evicted.
    Evicted(CacheBuffer),
}

/// Segmented Lru replacement policy.
///
/// The cache is hash-partitioned into [`ReplacementSlru::num_segments`] shards,
/// each holding an independent hot/warm/cold Lru triple with its own byte
/// budget of `capacity / num_segments`. Inserts, lookups and eviction only ever
/// touch the shard owning the key, so eviction scans a small shard-local list
/// instead of one global list, and no single hot list can consume the whole
/// budget.
///
/// A background maintainer keeps each shard's hot and warm lists within their
/// configured share of the shard budget ([`SLRU_DEFAULT_HOT_LRU_PCT`] and
/// [`SLRU_DEFAULT_WARM_LRU_PCT`]), demoting entries that were not touched twice
/// and promoting the ones that were. Because this policy is driven through
/// `&mut self` rather than by its own thread, the maintainer runs as an
/// explicit pass: [`ReplacementSlru::run_lru_maintainer_pass`] sweeps every
/// shard, and each `put` maintains just the shard it touched. Passes are
/// disabled by [`ReplacementSlru::test_config_lru_maintainer`].
pub struct ReplacementSlru {
    base: ReplacementPolicyBase,
    index: HashMap<Arc<str>, SlruEntry>,
    segments: Vec<SlruSegment>,
    arena: KeyArena,
    num_segments: usize,
    bytes_each_segment: usize,
    hot_lru_pct: u32,
    warm_lru_pct: u32,
    lru_maintainer_enabled: bool,
    mem_eviction_func: Option<MemEvictionHandler>,
}

impl ReplacementSlru {
    /// Evict entries on slabs marked for pool transfer or class reassignment.
    /// Detached handles continue to own their slots until they are dropped.
    pub fn evict_draining_slab_entries(&mut self) -> usize {
        self.evict_selected_slab_entries(CacheBuffer::is_on_draining_slab)
    }

    fn evict_selected_slab_entries(&mut self, select: impl Fn(&CacheBuffer) -> bool) -> usize {
        let keys: Vec<_> = self.index.iter()
            .filter(|(_, entry)| select(&entry.buffer))
            .map(|(key, _)| Arc::clone(key))
            .collect();
        keys.into_iter().filter_map(|key| self.evict_key(&key)).count()
    }

    pub fn new(capacity: usize) -> Self {
        Self::with_num_segments(capacity, SLRU_DEFAULT_NUM_SEGMENTS)
    }

    /// Build a policy with an explicit shard count. The request is rounded up to
    /// a power of two, and collapses to a single shard when `capacity` is
    /// smaller than the shard count.
    pub fn with_num_segments(capacity: usize, num_segments: usize) -> Self {
        let base = ReplacementPolicyBase::new(capacity);
        let num_segments = resolve_slru_num_segments(capacity, num_segments);
        let mut segments = Vec::with_capacity(num_segments);
        for _ in 0..num_segments {
            segments.push(SlruSegment::new());
        }
        Self {
            base,
            index: HashMap::new(),
            segments,
            arena: KeyArena::new(),
            num_segments,
            bytes_each_segment: capacity / num_segments,
            hot_lru_pct: SLRU_DEFAULT_HOT_LRU_PCT,
            warm_lru_pct: SLRU_DEFAULT_WARM_LRU_PCT,
            lru_maintainer_enabled: true,
            mem_eviction_func: None,
        }
    }

    pub fn init(&mut self) -> Result<(), CacheError> {
        self.base.init()
    }

    /// Drop every tracked buffer and return the policy to an empty state.
    ///
    /// As with the other policies, a successful reset leaves this one
    /// initialized and ready to accept buffers again; see the note on
    /// `ReplacementFifo::reset`.
    pub fn reset(&mut self) -> Result<(), CacheError> {
        self.index.clear();
        for segment in &mut self.segments {
            segment.used = 0;
            for list in &mut segment.lists {
                list.clear();
            }
        }
        self.arena.clear();
        self.base.used = 0;
        Ok(())
    }

    /// # Lifecycle
    ///
    /// A policy from `new` is **not initialized**, and an uninitialized policy
    /// discards what it is given: this returns an empty vector and the buffer is
    /// dropped, with no error. Call [`init`](Self::init) first.
    /// `is_initialized` on the policy base is the only way to tell.
    pub fn put(&mut self, buffer: CacheBuffer) -> Vec<CacheBuffer> {
        if !self.base.initialized {
            return Vec::new();
        }
        let key = buffer.shared_key();
        if key.is_empty() {
            return Vec::new();
        }
        let segment = self.pick_segment(key.as_ref());
        if let Some(old) = self.index.remove(key.as_ref()) {
            let space = cache_buffer_space(&old.buffer);
            self.detach(old.segment, old.lru, old.node, space);
            self.release_node(old.node);
        }
        let space = cache_buffer_space(&buffer);
        let node = self.alloc_node(Arc::clone(&key));
        self.attach_front(segment, HOT_LRU, node, space);
        self.index.insert(
            key,
            SlruEntry {
                buffer,
                flag: BUFFER_INIT,
                lru: HOT_LRU,
                segment,
                node,
            },
        );

        let mut evicted = Vec::new();
        if self.lru_maintainer_enabled {
            self.maintain_segment(segment, &mut evicted);
        }
        self.evict_segment(segment, &mut evicted);
        evicted
    }

    pub fn update_cache_buffer(
        &mut self,
        key: &str,
        old_data: &[u8],
        buffer: CacheBuffer,
    ) -> Result<(), CacheError> {
        if buffer.key() != key {
            return Err(CacheError::ReplaceMismatch);
        }
        let entry = self.index.get_mut(key).ok_or(CacheError::NotFound)?;
        if entry.buffer.data() != old_data {
            return Err(CacheError::ReplaceMismatch);
        }
        let old_space = cache_buffer_space(&entry.buffer);
        let new_space = cache_buffer_space(&buffer);
        entry.buffer = buffer;
        let segment = entry.segment;
        let lru = entry.lru;

        let shard = &mut self.segments[segment as usize];
        let list = &mut shard.lists[lru as usize];
        list.used = list.used.saturating_sub(old_space).saturating_add(new_space);
        shard.used = shard.used.saturating_sub(old_space).saturating_add(new_space);

        let mut evicted = Vec::new();
        self.evict_segment(segment, &mut evicted);
        Ok(())
    }

    /// Look up `key` and record the access.
    ///
    /// Only the access flag moves: an entry is not re-fronted in its list on a
    /// read. List position is decided by the maintainer and by eviction, which
    /// is what keeps this a segmented policy rather than a plain Lru — reading
    /// a key once does not jump it ahead of one that was read twice.
    pub fn get(&mut self, key: &str) -> Option<CacheBuffer> {
        let entry = self.index.get_mut(key)?;
        entry.flag = if entry.flag == BUFFER_INIT {
            BUFFER_FETCHED
        } else {
            BUFFER_ACTIVE
        };
        Some(clone_cache_buffer(&entry.buffer))
    }

    pub fn peek(&self, key: &str) -> Option<CacheBuffer> {
        self.index
            .get(key)
            .map(|entry| clone_cache_buffer(&entry.buffer))
    }

    pub fn delete(&mut self, key: &str) -> Option<CacheBuffer> {
        let entry = self.index.remove(key)?;
        let space = cache_buffer_space(&entry.buffer);
        self.detach(entry.segment, entry.lru, entry.node, space);
        self.release_node(entry.node);
        Some(entry.buffer)
    }

    pub fn capacity(&self) -> usize {
        self.base.capacity()
    }

    pub fn set_capacity(&mut self, capacity: usize) {
        self.base.set_capacity(capacity);
        self.update_segment_byte_limit();
        let mut evicted = Vec::new();
        for segment in 0..self.num_segments as u32 {
            self.evict_segment(segment, &mut evicted);
        }
    }

    pub fn used_space(&self) -> usize {
        self.segments.iter().map(|segment| segment.used).sum()
    }

    pub fn free_space(&self) -> usize {
        self.capacity().saturating_sub(self.used_space())
    }

    pub fn item_count(&self) -> usize {
        self.index.len()
    }

    /// Number of hash-partitioned shards.
    pub fn num_segments(&self) -> usize {
        self.num_segments
    }

    /// Byte budget of a single shard, i.e. `capacity / num_segments`.
    pub fn segment_byte_limit(&self) -> usize {
        self.bytes_each_segment
    }

    /// Bytes currently held by one shard across its hot, warm and cold lists.
    pub fn segment_used_size(&self, segment_id: usize) -> usize {
        self.segments
            .get(segment_id)
            .map(|segment| segment.used)
            .unwrap_or(0)
    }

    /// Bytes currently held by one hot/warm/cold list of one shard.
    pub fn list_used_size(&self, segment_id: usize, lru: u16) -> usize {
        self.segments
            .get(segment_id)
            .and_then(|segment| segment.lists.get(lru as usize))
            .map(|list| list.used)
            .unwrap_or(0)
    }

    /// Entry count of one hot/warm/cold list of one shard.
    pub fn list_item_count(&self, segment_id: usize, lru: u16) -> usize {
        self.segments
            .get(segment_id)
            .and_then(|segment| segment.lists.get(lru as usize))
            .map(|list| list.len)
            .unwrap_or(0)
    }

    /// Shard that owns `key`.
    pub fn segment_for_key(&self, key: &str) -> usize {
        self.pick_segment(key) as usize
    }

    pub fn hot_lru_pct(&self) -> u32 {
        self.hot_lru_pct
    }

    /// Set the share of a shard budget the hot list may hold, in percent.
    pub fn set_hot_lru_pct(&mut self, pct: u32) {
        self.hot_lru_pct = pct.min(100);
    }

    pub fn warm_lru_pct(&self) -> u32 {
        self.warm_lru_pct
    }

    /// Set the share of a shard budget the warm list may hold, in percent.
    pub fn set_warm_lru_pct(&mut self, pct: u32) {
        self.warm_lru_pct = pct.min(100);
    }

    /// Run one maintainer sweep across every shard, the work a background
    /// maintainer thread would do on its interval. Returns the buffers evicted
    /// by the sweep. Does nothing while the maintainer is disabled.
    pub fn run_lru_maintainer_pass(&mut self) -> Vec<CacheBuffer> {
        let mut evicted = Vec::new();
        if !self.base.initialized || !self.lru_maintainer_enabled {
            return evicted;
        }
        for segment in 0..self.num_segments as u32 {
            self.maintain_segment(segment, &mut evicted);
        }
        evicted
    }

    pub fn register_mem_eviction_handler<F>(&mut self, func: F)
    where
        F: Fn(CacheBuffer) + Send + Sync + 'static,
    {
        self.mem_eviction_func = Some(Arc::new(func));
    }

    pub fn test_check_lru_pos(&self, key: &str) -> u16 {
        self.index
            .get(key)
            .map(|entry| entry.lru)
            .unwrap_or(INVALID_LRU)
    }

    pub fn test_check_buffer_flag(&self, key: &str) -> u16 {
        self.index.get(key).map(|entry| entry.flag).unwrap_or(0)
    }

    pub fn test_config_lru_maintainer(&mut self, status: bool) {
        self.lru_maintainer_enabled = status;
    }

    pub fn test_wait_for_lru_maintainer(&self) {}

    pub fn test_notify_maintainer_move_complete(&self) {}

    fn pick_segment(&self, key: &str) -> u32 {
        if self.num_segments <= 1 {
            return 0;
        }
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        (hasher.finish() & (self.num_segments as u64 - 1)) as u32
    }

    fn update_segment_byte_limit(&mut self) {
        self.bytes_each_segment = self.base.capacity() / self.num_segments;
    }

    fn alloc_node(&mut self, key: Arc<str>) -> u32 {
        self.arena.alloc(key)
    }

    fn release_node(&mut self, node: u32) {
        self.arena.release(node);
    }

    fn attach_front(&mut self, segment: u32, lru: u16, node: u32, space: usize) {
        let shard = &mut self.segments[segment as usize];
        self.arena.link_front(&mut shard.lists[lru as usize], node);
        let list = &mut shard.lists[lru as usize];
        list.used = list.used.saturating_add(space);
        shard.used = shard.used.saturating_add(space);
    }

    fn detach(&mut self, segment: u32, lru: u16, node: u32, space: usize) {
        let shard = &mut self.segments[segment as usize];
        self.arena.unlink(&mut shard.lists[lru as usize], node);
        let list = &mut shard.lists[lru as usize];
        list.used = list.used.saturating_sub(space);
        shard.used = shard.used.saturating_sub(space);
    }

    /// Move `node` to the front of `to`. `from == to` re-fronts it in place.
    /// The shard total is unchanged: the payload stays in the same shard.
    fn move_node(&mut self, segment: u32, from: u16, to: u16, node: u32, space: usize) {
        let shard = &mut self.segments[segment as usize];
        self.arena.unlink(&mut shard.lists[from as usize], node);
        shard.lists[from as usize].used = shard.lists[from as usize].used.saturating_sub(space);
        self.arena.link_front(&mut shard.lists[to as usize], node);
        shard.lists[to as usize].used = shard.lists[to as usize].used.saturating_add(space);
    }

    fn list_tail(&self, segment: u32, lru: u16) -> Option<u32> {
        let tail = self.segments[segment as usize].lists[lru as usize].tail;
        if tail == KEY_LIST_NIL {
            None
        } else {
            Some(tail)
        }
    }

    fn node_key(&self, node: u32) -> Arc<str> {
        self.arena.shared_key(node)
    }

    fn segment_len(&self, segment: u32) -> usize {
        self.segments[segment as usize]
            .lists
            .iter()
            .map(|list| list.len)
            .sum()
    }

    /// Bound on how many reshuffles one drain loop may perform. Reshuffles move
    /// entries between lists without freeing bytes, so a loop that only ever
    /// reshuffles needs a stop condition; four passes over the shard is more
    /// than enough for every entry to be demoted and then evicted.
    fn drain_budget(&self, segment: u32) -> usize {
        self.segment_len(segment).saturating_mul(4).saturating_add(4)
    }

    fn drop_orphan_node(&mut self, segment: u32, lru: u16, node: u32) {
        self.detach(segment, lru, node, 0);
        self.release_node(node);
    }

    fn evict_segment(&mut self, segment: u32, evicted: &mut Vec<CacheBuffer>) {
        let budget = self.drain_budget(segment);
        let mut attempts = 0usize;
        while self.segments[segment as usize].used > self.bytes_each_segment && attempts <= budget {
            attempts = attempts.saturating_add(1);
            if let Some(buffer) = self.try_evict_or_shuffle_cold(segment) {
                evicted.push(buffer);
                continue;
            }
            if self.shuffle_hot_tail(segment) {
                continue;
            }
            if self.shuffle_warm_tail(segment) {
                continue;
            }
            if let Some(buffer) = self.force_evict_any_tail(segment) {
                evicted.push(buffer);
            } else {
                break;
            }
        }
    }

    fn try_evict_or_shuffle_cold(&mut self, segment: u32) -> Option<CacheBuffer> {
        let node = self.list_tail(segment, COLD_LRU)?;
        let key = self.node_key(node);
        let action = match self.index.get_mut(key.as_ref()) {
            None => SlruTailAction::Orphan,
            Some(entry) => {
                if entry.flag >= BUFFER_FETCHED {
                    entry.flag = BUFFER_ACTIVE;
                    entry.lru = WARM_LRU;
                    SlruTailAction::MoveTo(WARM_LRU, cache_buffer_space(&entry.buffer))
                } else {
                    SlruTailAction::Evict
                }
            }
        };
        match action {
            SlruTailAction::Orphan => {
                self.drop_orphan_node(segment, COLD_LRU, node);
                None
            }
            SlruTailAction::MoveTo(to, space) => {
                self.move_node(segment, COLD_LRU, to, node, space);
                None
            }
            SlruTailAction::Evict => self.evict_key(&key),
        }
    }

    fn shuffle_hot_tail(&mut self, segment: u32) -> bool {
        let Some(node) = self.list_tail(segment, HOT_LRU) else {
            return false;
        };
        let key = self.node_key(node);
        let action = match self.index.get_mut(key.as_ref()) {
            None => SlruTailAction::Orphan,
            Some(entry) => {
                let space = cache_buffer_space(&entry.buffer);
                if entry.flag >= BUFFER_FETCHED {
                    entry.flag = BUFFER_ACTIVE;
                    entry.lru = WARM_LRU;
                    SlruTailAction::MoveTo(WARM_LRU, space)
                } else {
                    entry.lru = COLD_LRU;
                    SlruTailAction::MoveTo(COLD_LRU, space)
                }
            }
        };
        match action {
            SlruTailAction::MoveTo(to, space) => self.move_node(segment, HOT_LRU, to, node, space),
            _ => self.drop_orphan_node(segment, HOT_LRU, node),
        }
        true
    }

    fn shuffle_warm_tail(&mut self, segment: u32) -> bool {
        let Some(node) = self.list_tail(segment, WARM_LRU) else {
            return false;
        };
        let key = self.node_key(node);
        let action = match self.index.get_mut(key.as_ref()) {
            None => SlruTailAction::Orphan,
            Some(entry) => {
                let space = cache_buffer_space(&entry.buffer);
                if entry.flag >= BUFFER_ACTIVE {
                    entry.flag = BUFFER_FETCHED;
                    SlruTailAction::MoveTo(WARM_LRU, space)
                } else {
                    entry.lru = COLD_LRU;
                    SlruTailAction::MoveTo(COLD_LRU, space)
                }
            }
        };
        match action {
            SlruTailAction::MoveTo(to, space) => self.move_node(segment, WARM_LRU, to, node, space),
            _ => self.drop_orphan_node(segment, WARM_LRU, node),
        }
        true
    }

    fn force_evict_any_tail(&mut self, segment: u32) -> Option<CacheBuffer> {
        for lru in [COLD_LRU, HOT_LRU, WARM_LRU] {
            let Some(node) = self.list_tail(segment, lru) else {
                continue;
            };
            let key = self.node_key(node);
            if let Some(buffer) = self.evict_key(&key) {
                return Some(buffer);
            }
            self.drop_orphan_node(segment, lru, node);
        }
        None
    }

    fn evict_key(&mut self, key: &str) -> Option<CacheBuffer> {
        let entry = self.index.remove(key)?;
        let space = cache_buffer_space(&entry.buffer);
        self.detach(entry.segment, entry.lru, entry.node, space);
        self.release_node(entry.node);
        if let Some(handler) = &self.mem_eviction_func {
            handler(clone_cache_buffer(&entry.buffer));
        }
        Some(entry.buffer)
    }

    fn hot_byte_limit(&self) -> usize {
        self.bytes_each_segment
            .saturating_mul(self.hot_lru_pct as usize)
            / 100
    }

    fn warm_byte_limit(&self) -> usize {
        self.bytes_each_segment
            .saturating_mul(self.warm_lru_pct as usize)
            / 100
    }

    /// One maintainer pass over a single shard: trim the hot list to its share
    /// of the shard budget, then the warm list to its share, then enforce the
    /// whole shard budget from the cold list.
    fn maintain_segment(&mut self, segment: u32, evicted: &mut Vec<CacheBuffer>) {
        let budget = self.drain_budget(segment);

        let hot_limit = self.hot_byte_limit();
        let mut attempts = 0usize;
        while self.segments[segment as usize].lists[HOT_LRU as usize].used > hot_limit
            && attempts <= budget
        {
            attempts = attempts.saturating_add(1);
            if !self.maintain_demote_tail(segment, HOT_LRU) {
                break;
            }
        }

        let warm_limit = self.warm_byte_limit();
        attempts = 0;
        while self.segments[segment as usize].lists[WARM_LRU as usize].used > warm_limit
            && attempts <= budget
        {
            attempts = attempts.saturating_add(1);
            if !self.maintain_demote_tail(segment, WARM_LRU) {
                break;
            }
        }

        attempts = 0;
        while self.segments[segment as usize].used > self.bytes_each_segment && attempts <= budget {
            attempts = attempts.saturating_add(1);
            match self.maintain_cold_tail(segment) {
                SlruMaintainerStep::Stop => break,
                SlruMaintainerStep::Moved => {}
                SlruMaintainerStep::Evicted(buffer) => evicted.push(buffer),
            }
        }
    }

    /// Maintainer step for a hot or warm list tail: an entry touched twice is
    /// promoted to the front of the warm list, anything else is demoted to the
    /// cold list. Either way the access flag is reset, so an entry that keeps
    /// cycling through the warm list without being touched again drains to cold
    /// on the next pass.
    fn maintain_demote_tail(&mut self, segment: u32, from: u16) -> bool {
        let Some(node) = self.list_tail(segment, from) else {
            return false;
        };
        let key = self.node_key(node);
        let action = match self.index.get_mut(key.as_ref()) {
            None => SlruTailAction::Orphan,
            Some(entry) => {
                let space = cache_buffer_space(&entry.buffer);
                let target = if entry.flag == BUFFER_ACTIVE {
                    WARM_LRU
                } else {
                    COLD_LRU
                };
                entry.flag = BUFFER_INIT;
                entry.lru = target;
                SlruTailAction::MoveTo(target, space)
            }
        };
        match action {
            SlruTailAction::MoveTo(to, space) => self.move_node(segment, from, to, node, space),
            _ => self.drop_orphan_node(segment, from, node),
        }
        true
    }

    fn maintain_cold_tail(&mut self, segment: u32) -> SlruMaintainerStep {
        let Some(node) = self.list_tail(segment, COLD_LRU) else {
            return SlruMaintainerStep::Stop;
        };
        let key = self.node_key(node);
        let action = match self.index.get_mut(key.as_ref()) {
            None => SlruTailAction::Orphan,
            Some(entry) => {
                if entry.flag == BUFFER_ACTIVE {
                    let space = cache_buffer_space(&entry.buffer);
                    entry.flag = BUFFER_INIT;
                    entry.lru = WARM_LRU;
                    SlruTailAction::MoveTo(WARM_LRU, space)
                } else {
                    SlruTailAction::Evict
                }
            }
        };
        match action {
            SlruTailAction::Orphan => {
                self.drop_orphan_node(segment, COLD_LRU, node);
                SlruMaintainerStep::Moved
            }
            SlruTailAction::MoveTo(to, space) => {
                self.move_node(segment, COLD_LRU, to, node, space);
                SlruMaintainerStep::Moved
            }
            SlruTailAction::Evict => match self.evict_key(&key) {
                Some(buffer) => SlruMaintainerStep::Evicted(buffer),
                None => SlruMaintainerStep::Stop,
            },
        }
    }
}

#[allow(non_snake_case)]
impl ReplacementSlru {
    pub fn Init(&mut self) -> Result<(), CacheError> {
        self.init()
    }

    pub fn Reset(&mut self) -> Result<(), CacheError> {
        self.reset()
    }

    pub fn Put(&mut self, buffer: CacheBuffer) -> Vec<CacheBuffer> {
        self.put(buffer)
    }

    pub fn UpdateCacheBuffer(
        &mut self,
        key: &str,
        old_data: &[u8],
        buffer: CacheBuffer,
    ) -> Result<(), CacheError> {
        self.update_cache_buffer(key, old_data, buffer)
    }

    pub fn Get(&mut self, key: &str) -> Option<CacheBuffer> {
        self.get(key)
    }

    pub fn Peek(&self, key: &str) -> Option<CacheBuffer> {
        self.peek(key)
    }

    pub fn Delete(&mut self, key: &str) -> Option<CacheBuffer> {
        self.delete(key)
    }

    pub fn GetCapacity(&self) -> usize {
        self.capacity()
    }

    pub fn SetCapacity(&mut self, capacity: usize) {
        self.set_capacity(capacity);
    }

    pub fn GetUsedSpace(&self) -> usize {
        self.used_space()
    }

    pub fn GetFreeSpace(&self) -> usize {
        self.free_space()
    }

    pub fn GetItemNum(&self) -> usize {
        self.item_count()
    }

    pub fn GetSegmentUsedSize(&self, segment_id: usize) -> usize {
        self.segment_used_size(segment_id)
    }

    pub fn GetSegmentByteLimit(&self) -> usize {
        self.segment_byte_limit()
    }

    pub fn GetListUsedSize(&self, segment_id: usize, lru: u16) -> usize {
        self.list_used_size(segment_id, lru)
    }

    pub fn PickSegment(&self, key: &str) -> usize {
        self.segment_for_key(key)
    }

    pub fn LRUMaintainerTask(&mut self) -> Vec<CacheBuffer> {
        self.run_lru_maintainer_pass()
    }

    pub fn RegisterMemEvictionHandler<F>(&mut self, func: F)
    where
        F: Fn(CacheBuffer) + Send + Sync + 'static,
    {
        self.register_mem_eviction_handler(func);
    }

    pub fn TEST_CheckLRUPos(&self, key: &str) -> u16 {
        self.test_check_lru_pos(key)
    }

    pub fn TEST_CheckBufferFlag(&self, key: &str) -> u16 {
        self.test_check_buffer_flag(key)
    }

    pub fn TEST_ConfigLRUMaintainer(&mut self, status: bool) {
        self.test_config_lru_maintainer(status);
    }

    pub fn TEST_WaitForLRUMaintainer(&self) {
        self.test_wait_for_lru_maintainer();
    }

    pub fn TEST_NotifyMaintainerMoveComplete(&self) {
        self.test_notify_maintainer_move_complete();
    }
}

/// A segmented Lru that can be shared across threads, holding one lock per
/// segment instead of one lock over the whole policy.
///
/// [`ReplacementSlru`] partitions its lists into segments, but it is driven
/// through `&mut self`, so a caller that shares it has to wrap the whole policy
/// in one lock and the partitioning buys nothing under concurrency. This type
/// keeps the same partitioning and gives each segment its own lock, so
/// operations on keys that hash to different segments do not wait on each
/// other. Each segment is an independent [`ReplacementSlru`] holding
/// `capacity / num_segments` bytes in a single internal segment, which is the
/// same layout, just reached through a per-segment lock.
///
/// The trade-off is unchanged from the single-threaded form: hash partitioning
/// is slightly less hit-rate-optimal than one global list, because a segment
/// can evict an entry that is globally warmer than one another segment keeps.
pub struct ConcurrentReplacementSlru {
    segments: Vec<Mutex<ReplacementSlru>>,
    num_segments: usize,
    capacity: usize,
    bytes_each_segment: usize,
}

/// A periodic slab maintenance task. Dropping it stops the worker.
#[must_use = "keep the worker handle alive to continue slab maintenance"]
#[derive(Debug)]
pub struct SlabRebalanceWorker {
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for SlabRebalanceWorker {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            if thread.thread().id() != std::thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

impl ConcurrentReplacementSlru {
    /// Periodically evict entries on draining slabs owned by this arena.
    /// The worker exits when the cache or arena is dropped.
    pub fn start_slab_rebalance_worker(
        self: &Arc<Self>,
        arena: &Arc<SlabArena>,
        interval: std::time::Duration,
    ) -> Result<SlabRebalanceWorker, CacheError> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let interval = interval.max(std::time::Duration::from_millis(1));
        let cache = Arc::downgrade(self);
        let arena = Arc::downgrade(arena);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let thread = std::thread::Builder::new().name("matrixcache-slab-rebalance".into())
            .spawn(move || {
                while !worker_stop.load(Ordering::Acquire) {
                    let (Some(cache), Some(arena)) = (cache.upgrade(), arena.upgrade()) else {
                        break;
                    };
                    if arena.has_draining_slabs() {
                        for segment in &cache.segments {
                            if worker_stop.load(Ordering::Acquire) {
                                break;
                            }
                            cache.lock(segment).evict_selected_slab_entries(|buffer| {
                                buffer.is_on_draining_slab_in(&arena)
                            });
                        }
                    }
                    drop(arena);
                    drop(cache);
                    std::thread::park_timeout(interval);
                }
            })?;
        Ok(SlabRebalanceWorker { stop, thread: Some(thread) })
    }

    /// Sweep each segment for entries backed by draining slabs.
    pub fn evict_draining_slab_entries(&self) -> usize {
        self.segments.iter()
            .map(|segment| self.lock(segment).evict_draining_slab_entries())
            .sum()
    }

    pub fn new(capacity: usize) -> Self {
        Self::with_num_segments(capacity, SLRU_DEFAULT_NUM_SEGMENTS)
    }

    /// Build a policy with an explicit segment count. The request is rounded up
    /// to a power of two, and collapses to a single segment when `capacity` is
    /// smaller than the segment count.
    pub fn with_num_segments(capacity: usize, num_segments: usize) -> Self {
        let num_segments = resolve_slru_num_segments(capacity, num_segments);
        let bytes_each_segment = capacity / num_segments;
        let mut segments = Vec::with_capacity(num_segments);
        for _ in 0..num_segments {
            // Each segment is a whole policy holding one internal segment, so
            // its byte budget is exactly this segment share.
            segments.push(Mutex::new(ReplacementSlru::with_num_segments(
                bytes_each_segment,
                1,
            )));
        }
        Self {
            segments,
            num_segments,
            capacity,
            bytes_each_segment,
        }
    }

    pub fn init(&self) -> Result<(), CacheError> {
        for segment in &self.segments {
            self.lock(segment).init()?;
        }
        Ok(())
    }

    pub fn reset(&self) -> Result<(), CacheError> {
        for segment in &self.segments {
            self.lock(segment).reset()?;
        }
        Ok(())
    }

    pub fn put(&self, buffer: CacheBuffer) -> Vec<CacheBuffer> {
        let index = self.segment_for_key(buffer.key());
        self.lock(&self.segments[index]).put(buffer)
    }

    pub fn get(&self, key: &str) -> Option<CacheBuffer> {
        let index = self.segment_for_key(key);
        self.lock(&self.segments[index]).get(key)
    }

    pub fn peek(&self, key: &str) -> Option<CacheBuffer> {
        let index = self.segment_for_key(key);
        self.lock(&self.segments[index]).peek(key)
    }

    pub fn delete(&self, key: &str) -> Option<CacheBuffer> {
        let index = self.segment_for_key(key);
        self.lock(&self.segments[index]).delete(key)
    }

    pub fn update_cache_buffer(
        &self,
        key: &str,
        old_data: &[u8],
        buffer: CacheBuffer,
    ) -> Result<(), CacheError> {
        let index = self.segment_for_key(key);
        self.lock(&self.segments[index]).update_cache_buffer(key, old_data, buffer)
    }

    /// Run one maintainer sweep over every segment, taking each segment lock in
    /// turn rather than holding one lock across the whole sweep.
    pub fn run_lru_maintainer_pass(&self) -> Vec<CacheBuffer> {
        let mut evicted = Vec::new();
        for segment in &self.segments {
            evicted.extend(self.lock(segment).run_lru_maintainer_pass());
        }
        evicted
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn used_space(&self) -> usize {
        self.segments
            .iter()
            .map(|segment| self.lock(segment).used_space())
            .sum()
    }

    pub fn free_space(&self) -> usize {
        self.capacity.saturating_sub(self.used_space())
    }

    pub fn item_count(&self) -> usize {
        self.segments
            .iter()
            .map(|segment| self.lock(segment).item_count())
            .sum()
    }

    pub fn num_segments(&self) -> usize {
        self.num_segments
    }

    pub fn segment_byte_limit(&self) -> usize {
        self.bytes_each_segment
    }

    pub fn segment_used_size(&self, segment_id: usize) -> usize {
        self.segments
            .get(segment_id)
            .map(|segment| self.lock(segment).used_space())
            .unwrap_or(0)
    }

    pub fn segment_item_count(&self, segment_id: usize) -> usize {
        self.segments
            .get(segment_id)
            .map(|segment| self.lock(segment).item_count())
            .unwrap_or(0)
    }

    /// Segment that owns `key`. Uses the same hash and mask as the
    /// single-threaded form, so a key lands in the same relative segment.
    pub fn segment_for_key(&self, key: &str) -> usize {
        if self.num_segments <= 1 {
            return 0;
        }
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        (hasher.finish() & (self.num_segments as u64 - 1)) as usize
    }

    pub fn set_hot_lru_pct(&self, pct: u32) {
        for segment in &self.segments {
            self.lock(segment).set_hot_lru_pct(pct);
        }
    }

    pub fn set_warm_lru_pct(&self, pct: u32) {
        for segment in &self.segments {
            self.lock(segment).set_warm_lru_pct(pct);
        }
    }

    pub fn test_config_lru_maintainer(&self, status: bool) {
        for segment in &self.segments {
            self.lock(segment).test_config_lru_maintainer(status);
        }
    }

    /// Register an eviction handler on every segment. The handler is shared, so
    /// it is called from whichever thread drives the eviction and must be
    /// `Send + Sync`.
    pub fn register_mem_eviction_handler<F>(&self, func: F)
    where
        F: Fn(CacheBuffer) + Send + Sync + 'static,
    {
        let shared = Arc::new(func);
        for segment in &self.segments {
            let handler = Arc::clone(&shared);
            self.lock(segment).register_mem_eviction_handler(move |buffer| handler(buffer));
        }
    }

    /// A poisoned segment lock means another thread panicked mid-update, which
    /// would leave that segment inconsistent. Recovering the guard keeps the
    /// remaining segments usable rather than cascading the panic across every
    /// caller.
    fn lock<'a>(&self, segment: &'a Mutex<ReplacementSlru>) -> std::sync::MutexGuard<'a, ReplacementSlru> {
        segment.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[allow(non_snake_case)]
impl ConcurrentReplacementSlru {
    pub fn Init(&self) -> Result<(), CacheError> {
        self.init()
    }

    pub fn Reset(&self) -> Result<(), CacheError> {
        self.reset()
    }

    pub fn Put(&self, buffer: CacheBuffer) -> Vec<CacheBuffer> {
        self.put(buffer)
    }

    pub fn Get(&self, key: &str) -> Option<CacheBuffer> {
        self.get(key)
    }

    pub fn Peek(&self, key: &str) -> Option<CacheBuffer> {
        self.peek(key)
    }

    pub fn Delete(&self, key: &str) -> Option<CacheBuffer> {
        self.delete(key)
    }

    pub fn GetCapacity(&self) -> usize {
        self.capacity()
    }

    pub fn GetUsedSpace(&self) -> usize {
        self.used_space()
    }

    pub fn GetFreeSpace(&self) -> usize {
        self.free_space()
    }

    pub fn GetItemNum(&self) -> usize {
        self.item_count()
    }

    pub fn GetSegmentUsedSize(&self, segment_id: usize) -> usize {
        self.segment_used_size(segment_id)
    }

    pub fn GetSegmentByteLimit(&self) -> usize {
        self.segment_byte_limit()
    }

    pub fn PickSegment(&self, key: &str) -> usize {
        self.segment_for_key(key)
    }

    pub fn LRUMaintainerTask(&self) -> Vec<CacheBuffer> {
        self.run_lru_maintainer_pass()
    }
}
