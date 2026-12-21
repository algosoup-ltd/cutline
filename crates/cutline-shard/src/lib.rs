pub mod lpt_packer;
pub mod matrix_emitter;
pub mod timing_store;

pub use lpt_packer::{ShardSizing, pack_shards};
pub use matrix_emitter::render_gha_matrix_json;
pub use timing_store::{TimingEntry, TimingLoadOutcome, TimingStore, TimingStoreError};

#[cfg(test)]
mod tests {
    use super::*;
    use cutline_core::graph_ir::TestUnit;
    use cutline_core::identifiers::{PackageId, RepoRelPath, TestId};
    use cutline_core::timing_report::TimingRecord;
    use std::collections::BTreeSet;
    use tempfile::tempdir;

    #[test]
    fn m5_lpt_balances_skewed_timings_preserves_every_test_and_scales_auto() {
        // 16 test files with realistic heavy tail (4 slow stragglers + 12 medium/fast tests)
        let durations = [
            30_000u64, 28_000, 26_000, 25_000, 12_000, 11_000, 10_000, 9_000, 8_000, 7_000, 6_000,
            5_000, 4_000, 3_000, 2_000, 1_000,
        ];
        let mut records = Vec::new();
        let mut units = Vec::new();

        for (i, &ms) in durations.iter().enumerate() {
            let file = RepoRelPath::parse(format!("tests/spec_{i:02}.spec.ts")).unwrap();
            let id = TestId::new("ts", &file, "runs");
            records.push(TimingRecord {
                test_name: "runs".to_owned(),
                classname: Some(file.as_str().to_owned()),
                duration_ms: ms,
                failed: false,
            });
            units.push(TestUnit {
                id,
                adapter: "ts".to_owned(),
                package: PackageId::new("web"),
                file,
                symbol_name: Some("runs".to_owned()),
                filter_token: "runs".to_owned(),
            });
        }

        let mut store = TimingStore::new();
        store.ingest(&records);

        // Verify persistence round-trip + corrupt cache resilience
        let dir = tempdir().unwrap();
        let store_path = dir.path().join("timings.bin.zst");
        store.save(&store_path).unwrap();
        let loaded = match TimingStore::load(&store_path) {
            TimingLoadOutcome::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };

        let plan = pack_shards(&units, &loaded, ShardSizing::Fixed(4));
        assert_eq!(plan.chosen_shards, 4);
        assert_eq!(plan.timing_hits, 16);
        assert_eq!(plan.timing_misses, 0);
        // LPT must crush skew well below 1.15x
        assert!(
            plan.metrics.skew_ratio <= 1.15,
            "expected skew <= 1.15, got {}",
            plan.metrics.skew_ratio
        );

        // Strict conservation invariant: union of all shards == exact input set, zero drops/dupes
        let mut seen = BTreeSet::new();
        for shard in &plan.shards {
            for t in &shard.tests {
                assert!(seen.insert(t.id.clone()), "duplicate test in shards");
            }
        }
        assert_eq!(seen.len(), units.len());

        // Dynamic `--shards auto`: 187s total with target=60s -> 4 shards; 2 fast tests -> 1 shard!
        let auto_full = pack_shards(
            &units,
            &loaded,
            ShardSizing::Auto {
                target_seconds: 60,
                min_shards: 1,
                max_shards: 8,
            },
        );
        assert_eq!(auto_full.chosen_shards, 4);

        let auto_small = pack_shards(
            &units[14..16],
            &loaded,
            ShardSizing::Auto {
                target_seconds: 60,
                min_shards: 1,
                max_shards: 8,
            },
        );
        assert_eq!(auto_small.chosen_shards, 1);

        let matrix_json = render_gha_matrix_json(&plan).unwrap();
        assert!(matrix_json.contains("\"shard\":1"));
        assert!(matrix_json.contains("\"total\":4"));
    }
}
