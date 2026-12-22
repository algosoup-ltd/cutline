pub mod lpt_packer;
pub mod matrix_emitter;
pub mod timing_store;

pub use lpt_packer::{ShardPackOptions, ShardSizing, pack_shards, pack_shards_with_options};
pub use matrix_emitter::render_gha_matrix_json;
pub use timing_store::{
    TimingEntry, TimingEstimate, TimingLoadOutcome, TimingSource, TimingStore, TimingStoreError,
};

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

        let dir = tempdir().unwrap();
        let store_path = dir.path().join("timings.bin.zst");
        store.save(&store_path).unwrap();
        let loaded = match TimingStore::load(&store_path) {
            TimingLoadOutcome::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };

        let plan = pack_shards(&units, &loaded, ShardSizing::Fixed(4));
        assert_eq!(plan.chosen_shards, 4);
        assert_eq!(plan.timing_exact_hits, 16);
        assert_eq!(plan.timing_misses, 0);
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

        // Dynamic `--shards auto` with zero boot overhead matches target_seconds cleanly
        let auto_full = pack_shards_with_options(
            &units,
            &loaded,
            ShardSizing::Auto {
                target_seconds: 60,
                min_shards: 1,
                max_shards: 8,
            },
            ShardPackOptions {
                boot_overhead_ms: 0,
                ..ShardPackOptions::default()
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

    #[test]
    fn level2_boulder_splitting_breaks_12m_file_across_4_shards_with_zero_drops() {
        // Synthetic 12-minute boulder file (12 tests x 60s each = 720s) alongside 50 fast 5s files (250s total).
        // Total = 970s. Without boulder splitting, 4 shards cannot beat 720s (12m).
        // With Level 2 boulder splitting, 4 shards should land around ~245s (~4.1m) with skew <= 1.10!
        let boulder_file = RepoRelPath::parse("tests/integration_boulder.spec.ts").unwrap();
        let mut records = Vec::new();
        let mut units = Vec::new();

        for i in 0..12 {
            let name = format!("slow_case_{i:02}");
            records.push(TimingRecord {
                test_name: name.clone(),
                classname: Some(boulder_file.as_str().to_owned()),
                duration_ms: 60_000,
                failed: false,
            });
            units.push(TestUnit {
                id: TestId::new("ts", &boulder_file, &name),
                adapter: "ts".to_owned(),
                package: PackageId::new("web"),
                file: boulder_file.clone(),
                symbol_name: Some(name.clone()),
                filter_token: name,
            });
        }

        for i in 0..50 {
            let file = RepoRelPath::parse(format!("tests/unit_{i:02}.spec.ts")).unwrap();
            let name = format!("fast_{i:02}");
            records.push(TimingRecord {
                test_name: name.clone(),
                classname: Some(file.as_str().to_owned()),
                duration_ms: 5_000,
                failed: false,
            });
            units.push(TestUnit {
                id: TestId::new("ts", &file, &name),
                adapter: "ts".to_owned(),
                package: PackageId::new("web"),
                file,
                symbol_name: Some(name.clone()),
                filter_token: name,
            });
        }

        let mut store = TimingStore::new();
        store.ingest(&records);

        let plan = pack_shards(&units, &store, ShardSizing::Fixed(4));
        assert_eq!(plan.chosen_shards, 4);
        assert_eq!(plan.split_boulder_files, vec![boulder_file]);
        // Makespan drops from 720s (12m) to <= 260s (~4.3m)!
        assert!(
            plan.metrics.max_shard_ms <= 260_000,
            "expected boulder makespan <= 260s, got {}ms",
            plan.metrics.max_shard_ms
        );
        assert!(plan.metrics.skew_ratio <= 1.10);

        // Conservation invariant: every single test appears in exactly one shard.
        let mut seen = BTreeSet::new();
        for shard in &plan.shards {
            for t in &shard.tests {
                assert!(seen.insert(t.id.clone()), "duplicate test across shards");
            }
        }
        assert_eq!(seen.len(), units.len());
    }

    #[test]
    fn level2_boot_aware_auto_stops_at_amdahl_knee_and_interpolates_cold_tests() {
        // 8 files x 25s = 200s total. With 60s boot overhead and 60s target:
        // K=1: 60 + 200 = 260s
        // K=2: 60 + 100 = 160s (saved 100s = 38.5% -> worth it)
        // K=3: 60 + 75  = 135s (saved 25s = 15.6% -> worth it)
        // K=4: 60 + 50  = 110s (saved 25s = 18.5% -> worth it)
        // K=5: 60 + 50  = 110s (saved 0s -> Amdahl knee! Must stop at 4, NOT waste 8 runners!)
        let mut records = Vec::new();
        let mut units = Vec::new();
        for i in 0..8 {
            let file = RepoRelPath::parse(format!("tests/api/spec_{i}.spec.ts")).unwrap();
            let name = format!("case_{i}");
            records.push(TimingRecord {
                test_name: name.clone(),
                classname: Some(file.as_str().to_owned()),
                duration_ms: 25_000,
                failed: false,
            });
            units.push(TestUnit {
                id: TestId::new("ts", &file, &name),
                adapter: "ts".to_owned(),
                package: PackageId::new("api"),
                file,
                symbol_name: Some(name.clone()),
                filter_token: name,
            });
        }
        let mut store = TimingStore::new();
        store.ingest(&records);

        let plan = pack_shards_with_options(
            &units,
            &store,
            ShardSizing::Auto {
                target_seconds: 60,
                min_shards: 1,
                max_shards: 8,
            },
            ShardPackOptions {
                boot_overhead_ms: 60_000,
                boulder_ratio: 1.25,
                min_marginal_gain_pct: 10.0,
            },
        );
        assert_eq!(plan.chosen_shards, 4);
        assert_eq!(plan.metrics.boot_overhead_ms, 60_000);
        assert_eq!(plan.metrics.predicted_wall_clock_ms, 110_000);

        // Verify hierarchical cold-start lookup: unseen test in `tests/api/new.spec.ts` inherits dir median 25s!
        let unseen_in_dir = TestUnit {
            id: TestId::new(
                "ts",
                &RepoRelPath::parse("tests/api/new.spec.ts").unwrap(),
                "brand_new",
            ),
            adapter: "ts".to_owned(),
            package: PackageId::new("api"),
            file: RepoRelPath::parse("tests/api/new.spec.ts").unwrap(),
            symbol_name: Some("brand_new".to_owned()),
            filter_token: "brand_new".to_owned(),
        };
        let est = store.estimate_test(&unseen_in_dir, store.p75_duration_ms());
        assert_eq!(est.source, TimingSource::DirectoryMedian);
        assert_eq!(est.duration_ms, 25_000);
    }

    #[test]
    fn loads_and_migrates_legacy_v1_timing_store_without_losing_history() {
        use std::collections::BTreeMap;
        #[derive(serde::Serialize)]
        struct LegacyV1 {
            schema_version: u32,
            entries: BTreeMap<String, TimingEntry>,
        }
        let dir = tempdir().unwrap();
        let path = dir.path().join("legacy_v1.bin.zst");
        let legacy = LegacyV1 {
            schema_version: 1,
            entries: BTreeMap::from([(
                "tests/a.spec.ts::runs".to_owned(),
                TimingEntry {
                    ewma_ms: 4200,
                    samples: 5,
                    fail_count: 1,
                    last_failed: false,
                },
            )]),
        };
        let payload = postcard::to_allocvec(&legacy).unwrap();
        let compressed = zstd::stream::encode_all(payload.as_slice(), 3).unwrap();
        let mut raw = Vec::from(*timing_store::TIMING_STORE_MAGIC);
        raw.extend_from_slice(&1u32.to_le_bytes());
        raw.extend_from_slice(&compressed);
        std::fs::write(&path, raw).unwrap();

        match TimingStore::load(&path) {
            TimingLoadOutcome::Loaded(migrated) => {
                assert_eq!(
                    migrated.schema_version,
                    timing_store::TIMING_STORE_SCHEMA_VERSION
                );
                assert_eq!(migrated.entries["tests/a.spec.ts::runs"].ewma_ms, 4200);
                assert_eq!(migrated.entries["tests/a.spec.ts::runs"].samples, 5);
            }
            other => panic!("expected v1 migration to succeed, got {other:?}"),
        }
    }
}
