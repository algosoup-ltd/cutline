use crate::graph_ir::TestUnit;
use crate::identifiers::{RepoRelPath, TestId};
use crate::snapshot_store::{CoverageIndex, LineCoverageSpan};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

/// Inclusive 1-based source line range (`start_line..=end_line`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LineRange {
    pub start_line: u32,
    pub end_line: u32,
}

impl LineRange {
    pub fn new(start_line: u32, end_line: u32) -> Self {
        Self {
            start_line: start_line.min(end_line),
            end_line: start_line.max(end_line),
        }
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.start_line <= other.end_line && other.start_line <= self.end_line
    }
}

/// Normalised per-test line coverage record parsed from any supported coverage report format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawCoverageHit {
    pub file: RepoRelPath,
    pub start_line: u32,
    pub end_line: u32,
    pub test_key: String,
}

/// Diagnostic summary returned after merging coverage records into a `CoverageIndex`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CoverageIngestStats {
    pub raw_hits: usize,
    pub matched_hits: usize,
    pub unmatched_hits: usize,
    pub files_indexed: usize,
    pub spans_stored: usize,
}

#[derive(Debug, Error)]
pub enum CoverageParseError {
    #[error("invalid coverage JSON: {0}")]
    InvalidJson(String),
    #[error("invalid coverage format: {0}")]
    InvalidFormat(String),
}

/// Parses `coverage json --show-contexts` output produced by `pytest --cov --cov-context=test`.
///
/// Expected shape:
/// `{ "files": { "src/app.py": { "contexts": { "12": ["tests/test_app.py::test_x|run"] } } } }`
pub fn parse_coverage_py_json(raw: &str) -> Result<Vec<RawCoverageHit>, CoverageParseError> {
    let root: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| CoverageParseError::InvalidJson(e.to_string()))?;
    let Some(files) = root.get("files").and_then(serde_json::Value::as_object) else {
        return Err(CoverageParseError::InvalidFormat(
            "coverage.py JSON missing top-level 'files' object".to_owned(),
        ));
    };

    let mut hits = Vec::new();
    for (file_path, file_obj) in files {
        let Some(rel) = normalise_repo_path(file_path, None) else {
            continue;
        };
        let Some(contexts) = file_obj
            .get("contexts")
            .and_then(serde_json::Value::as_object)
        else {
            continue;
        };
        for (line_str, ctx_list) in contexts {
            let Ok(line_no) = line_str.parse::<u32>() else {
                continue;
            };
            if line_no == 0 {
                continue;
            }
            let Some(arr) = ctx_list.as_array() else {
                continue;
            };
            for ctx_val in arr {
                let Some(ctx) = ctx_val.as_str() else {
                    continue;
                };
                let cleaned = clean_pytest_context(ctx);
                if cleaned.is_empty() {
                    continue;
                }
                hits.push(RawCoverageHit {
                    file: rel.clone(),
                    start_line: line_no,
                    end_line: line_no,
                    test_key: cleaned.to_owned(),
                });
            }
        }
    }
    Ok(hits)
}

/// Parses LCOV `.info` records with per-test `TN:<test_name>`, `SF:<source_file>`, and `DA:<line>,<hits>`.
///
/// Supports Vitest/Jest/c8 LCOV output, `cargo llvm-cov --lcov`, and multi-record concatenated files.
pub fn parse_lcov(
    raw: &str,
    default_test_key: Option<&str>,
) -> Result<Vec<RawCoverageHit>, CoverageParseError> {
    let mut hits = Vec::new();
    let mut current_test: Option<String> = default_test_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut current_file: Option<RepoRelPath> = None;

    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(tn) = line.strip_prefix("TN:") {
            let trimmed = tn.trim();
            if !trimmed.is_empty() {
                current_test = Some(trimmed.to_owned());
            }
        } else if let Some(sf) = line.strip_prefix("SF:") {
            current_file = normalise_repo_path(sf.trim(), None);
        } else if let Some(da) = line.strip_prefix("DA:") {
            let mut parts = da.split(',');
            let line_no = parts.next().and_then(|s| s.trim().parse::<u32>().ok());
            let count = parts.next().and_then(|s| s.trim().parse::<u64>().ok());
            if let (Some(l), Some(c), Some(file), Some(test_key)) =
                (line_no, count, current_file.as_ref(), current_test.as_ref())
                && l > 0
                && c > 0
            {
                hits.push(RawCoverageHit {
                    file: file.clone(),
                    start_line: l,
                    end_line: l,
                    test_key: test_key.clone(),
                });
            }
        } else if line == "end_of_record" {
            current_file = None;
        }
    }

    Ok(hits)
}

/// Parses per-test JS/TS coverage JSON emitted by Vitest/Jest/Istanbul hooks.
///
/// Accepts two clean shapes:
/// 1. Array of records: `[{ "test": "spec.ts::works", "files": { "src/a.ts": [10, 11] } }]`
/// 2. Map keyed by test name: `{ "<test>": { "<file>": [10, 11] } }` or Istanbul statement maps
///    `{ "<test>": { "<file>": { "statementMap": { "0": { "start": {"line": 10}, "end": {"line": 12} } }, "s": { "0": 1 } } } }`.
pub fn parse_istanbul_per_test_json(raw: &str) -> Result<Vec<RawCoverageHit>, CoverageParseError> {
    let root: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| CoverageParseError::InvalidJson(e.to_string()))?;
    let mut hits = Vec::new();

    if let Some(arr) = root.as_array() {
        for item in arr {
            let Some(test_key) = item
                .get("test")
                .or_else(|| item.get("test_id"))
                .and_then(serde_json::Value::as_str)
            else {
                continue;
            };
            if let Some(files) = item.get("files").and_then(serde_json::Value::as_object) {
                extract_test_files_map(test_key, files, &mut hits);
            }
        }
        return Ok(hits);
    }

    if let Some(obj) = root.as_object() {
        for (test_key, files_val) in obj {
            if let Some(files) = files_val.as_object() {
                extract_test_files_map(test_key, files, &mut hits);
            }
        }
        return Ok(hits);
    }

    Err(CoverageParseError::InvalidFormat(
        "expected JSON array or per-test object map".to_owned(),
    ))
}

/// Parses `go test -coverprofile` output (`pkg/file.go:start.col,end.col stmts count`)
/// attributed to `test_key` (which may be a test name, `file::TestFoo`, or package key).
pub fn parse_go_coverprofile(
    raw: &str,
    test_key: &str,
    module_prefix: Option<&str>,
) -> Result<Vec<RawCoverageHit>, CoverageParseError> {
    let trimmed_key = test_key.trim();
    if trimmed_key.is_empty() {
        return Err(CoverageParseError::InvalidFormat(
            "go coverprofile ingestion requires a non-empty test key".to_owned(),
        ));
    }

    let mut hits = Vec::new();
    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("mode:") {
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(loc) = fields.next() else {
            continue;
        };
        let _num_stmt = fields.next();
        let Some(count_str) = fields.next() else {
            continue;
        };
        let Ok(count) = count_str.parse::<u64>() else {
            continue;
        };
        if count == 0 {
            continue;
        }
        let Some((file_part, range_part)) = loc.rsplit_once(':') else {
            continue;
        };
        let Some((start_pos, end_pos)) = range_part.split_once(',') else {
            continue;
        };
        let start_line = start_pos
            .split('.')
            .next()
            .and_then(|s| s.parse::<u32>().ok());
        let end_line = end_pos
            .split('.')
            .next()
            .and_then(|s| s.parse::<u32>().ok());
        let (Some(s), Some(e)) = (start_line, end_line) else {
            continue;
        };
        if s == 0 || e == 0 {
            continue;
        }
        if let Some(rel) = normalise_repo_path(file_part, module_prefix) {
            let range = LineRange::new(s, e);
            hits.push(RawCoverageHit {
                file: rel,
                start_line: range.start_line,
                end_line: range.end_line,
                test_key: trimmed_key.to_owned(),
            });
        }
    }

    Ok(hits)
}

/// Merges normalised coverage hits into `index`, resolving test names against `discovered_tests`
/// and compacting contiguous lines sharing the same covering test set into `LineCoverageSpan`s.
pub fn merge_into_coverage_index(
    index: &mut CoverageIndex,
    hits: &[RawCoverageHit],
    discovered_tests: &[TestUnit],
) -> CoverageIngestStats {
    let lookup = build_test_lookup(discovered_tests);
    let mut stats = CoverageIngestStats {
        raw_hits: hits.len(),
        ..CoverageIngestStats::default()
    };

    // Expand existing spans into per-file line -> TestId sets so merging is idempotent & compacted.
    let mut lines_by_file: BTreeMap<RepoRelPath, BTreeMap<u32, BTreeSet<TestId>>> = BTreeMap::new();
    for (file, spans) in &index.spans_by_file {
        let file_map = lines_by_file.entry(file.clone()).or_default();
        for span in spans {
            for line in span.start_line..=span.end_line {
                let set = file_map.entry(line).or_default();
                for tid in &span.test_ids {
                    set.insert(tid.clone());
                }
            }
        }
    }

    for hit in hits {
        let resolved = resolve_test_ids(&hit.test_key, &lookup);
        if resolved.is_empty() {
            stats.unmatched_hits += 1;
            continue;
        }
        stats.matched_hits += 1;
        let file_map = lines_by_file.entry(hit.file.clone()).or_default();
        let range = LineRange::new(hit.start_line, hit.end_line);
        for line in range.start_line..=range.end_line {
            let set = file_map.entry(line).or_default();
            for tid in &resolved {
                set.insert(tid.clone());
            }
        }
    }

    // Compact contiguous lines with identical covering TestId sets into sorted LineCoverageSpans.
    let mut compacted: BTreeMap<RepoRelPath, Vec<LineCoverageSpan>> = BTreeMap::new();
    let mut total_spans = 0usize;
    for (file, line_map) in lines_by_file {
        let mut spans: Vec<LineCoverageSpan> = Vec::new();
        for (line, tids) in line_map {
            if tids.is_empty() {
                continue;
            }
            let tid_vec: Vec<TestId> = tids.into_iter().collect();
            if let Some(last) = spans.last_mut()
                && last.end_line + 1 == line
                && last.test_ids == tid_vec
            {
                last.end_line = line;
                continue;
            }
            spans.push(LineCoverageSpan {
                start_line: line,
                end_line: line,
                test_ids: tid_vec,
            });
        }
        if !spans.is_empty() {
            total_spans += spans.len();
            compacted.insert(file, spans);
        }
    }

    stats.files_indexed = compacted.len();
    stats.spans_stored = total_spans;
    index.spans_by_file = compacted;
    stats
}

fn extract_test_files_map(
    test_key: &str,
    files: &serde_json::Map<String, serde_json::Value>,
    out: &mut Vec<RawCoverageHit>,
) {
    let trimmed = test_key.trim();
    if trimmed.is_empty() {
        return;
    }
    for (file_path, val) in files {
        let Some(rel) = normalise_repo_path(file_path, None) else {
            continue;
        };
        if let Some(lines) = val.as_array() {
            for l in lines {
                if let Some(line_no) = l.as_u64().and_then(|n| u32::try_from(n).ok())
                    && line_no > 0
                {
                    out.push(RawCoverageHit {
                        file: rel.clone(),
                        start_line: line_no,
                        end_line: line_no,
                        test_key: trimmed.to_owned(),
                    });
                }
            }
        } else if let Some(obj) = val.as_object() {
            // Istanbul format: `{ "statementMap": { id: { start: { line }, end: { line } } }, "s": { id: count } }`
            let Some(stmt_map) = obj
                .get("statementMap")
                .and_then(serde_json::Value::as_object)
            else {
                continue;
            };
            let Some(counts) = obj.get("s").and_then(serde_json::Value::as_object) else {
                continue;
            };
            for (stmt_id, count_val) in counts {
                if count_val.as_u64().unwrap_or(0) == 0 {
                    continue;
                }
                let Some(loc) = stmt_map.get(stmt_id) else {
                    continue;
                };
                let start = loc
                    .get("start")
                    .and_then(|s| s.get("line"))
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok());
                let end = loc
                    .get("end")
                    .and_then(|s| s.get("line"))
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .or(start);
                if let (Some(s), Some(e)) = (start, end)
                    && s > 0
                    && e > 0
                {
                    let range = LineRange::new(s, e);
                    out.push(RawCoverageHit {
                        file: rel.clone(),
                        start_line: range.start_line,
                        end_line: range.end_line,
                        test_key: trimmed.to_owned(),
                    });
                }
            }
        }
    }
}

fn clean_pytest_context(ctx: &str) -> &str {
    let trimmed = ctx.trim();
    if trimmed.is_empty() {
        return "";
    }
    // Strip `|run`, `|setup`, `|teardown` suffixes emitted by pytest-cov `--cov-context=test`.
    let no_phase = trimmed.split('|').next().unwrap_or(trimmed).trim();
    // Strip parametrize bracket suffixes (`test_foo[case1]` -> `test_foo`).
    no_phase.split('[').next().unwrap_or(no_phase).trim()
}

fn normalise_repo_path(raw_path: &str, strip_prefix: Option<&str>) -> Option<RepoRelPath> {
    let mut normalized = raw_path.replace('\\', "/");
    if let Some(prefix) = strip_prefix {
        let p = prefix.trim_end_matches('/');
        if let Some(rest) = normalized.strip_prefix(&format!("{p}/")) {
            normalized = rest.to_owned();
        }
    }
    let trimmed = normalized.trim_start_matches("./");
    RepoRelPath::parse(trimmed).ok()
}

struct TestLookup {
    by_exact: BTreeMap<String, Vec<TestId>>,
    by_file: BTreeMap<String, Vec<TestId>>,
    by_symbol: BTreeMap<String, Vec<TestId>>,
}

fn build_test_lookup(tests: &[TestUnit]) -> TestLookup {
    let mut by_exact: BTreeMap<String, Vec<TestId>> = BTreeMap::new();
    let mut by_file: BTreeMap<String, Vec<TestId>> = BTreeMap::new();
    let mut by_symbol: BTreeMap<String, Vec<TestId>> = BTreeMap::new();

    for t in tests {
        by_exact
            .entry(t.id.as_str().to_owned())
            .or_default()
            .push(t.id.clone());
        by_exact
            .entry(t.filter_token.clone())
            .or_default()
            .push(t.id.clone());
        if let Some(ref sym) = t.symbol_name {
            by_exact
                .entry(format!("{}::{sym}", t.file.as_str()))
                .or_default()
                .push(t.id.clone());
            // Python pytest nodeids may use dotted module paths (`tests.test_api::test_x`)
            let dotted = t.file.as_str().trim_end_matches(".py").replace('/', ".");
            by_exact
                .entry(format!("{dotted}.{sym}"))
                .or_default()
                .push(t.id.clone());
            by_symbol.entry(sym.clone()).or_default().push(t.id.clone());
        }
        by_file
            .entry(t.file.as_str().to_owned())
            .or_default()
            .push(t.id.clone());
    }

    TestLookup {
        by_exact,
        by_file,
        by_symbol,
    }
}

fn resolve_test_ids(test_key: &str, lookup: &TestLookup) -> Vec<TestId> {
    if let Some(ids) = lookup.by_exact.get(test_key) {
        return ids.clone();
    }
    if let Some(ids) = lookup.by_file.get(test_key) {
        return ids.clone();
    }
    // Try stripping class segment from `file.py::ClassName::test_method` -> `file.py::test_method`
    if let Some((file_part, tail)) = test_key.split_once("::")
        && let Some((_, method)) = tail.rsplit_once("::")
    {
        let fallback_key = format!("{file_part}::{method}");
        if let Some(ids) = lookup.by_exact.get(&fallback_key) {
            return ids.clone();
        }
    }
    if let Some(ids) = lookup.by_symbol.get(test_key) {
        return ids.clone();
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identifiers::PackageId;

    fn sample_tests() -> Vec<TestUnit> {
        let py_file = RepoRelPath::parse("tests/test_routes.py").unwrap();
        let ts_file = RepoRelPath::parse("web/e2e/albums.spec.ts").unwrap();
        let go_file = RepoRelPath::parse("pkg/api/handler_test.go").unwrap();
        vec![
            TestUnit {
                id: TestId::new("python", &py_file, "test_create_album"),
                adapter: "python".to_owned(),
                package: PackageId::new("app"),
                file: py_file.clone(),
                symbol_name: Some("test_create_album".to_owned()),
                filter_token: "tests/test_routes.py::test_create_album".to_owned(),
            },
            TestUnit {
                id: TestId::new("ts", &ts_file, "creates album via HTTP"),
                adapter: "ts".to_owned(),
                package: PackageId::new("web"),
                file: ts_file,
                symbol_name: Some("creates album via HTTP".to_owned()),
                filter_token: "creates album via HTTP".to_owned(),
            },
            TestUnit {
                id: TestId::new("go", &go_file, "TestAlbumHandler"),
                adapter: "go".to_owned(),
                package: PackageId::new("root"),
                file: go_file,
                symbol_name: Some("TestAlbumHandler".to_owned()),
                filter_token: "TestAlbumHandler".to_owned(),
            },
        ]
    }

    #[test]
    fn parses_coverage_py_json_and_compacts_contiguous_spans() {
        let raw = r#"{
            "files": {
                "src/routes.py": {
                    "contexts": {
                        "10": ["tests/test_routes.py::test_create_album|run"],
                        "11": ["tests/test_routes.py::test_create_album|run"],
                        "12": ["tests/test_routes.py::test_create_album[case1]|run"],
                        "25": [""]
                    }
                }
            }
        }"#;
        let hits = parse_coverage_py_json(raw).unwrap();
        assert_eq!(hits.len(), 3);
        let mut idx = CoverageIndex::default();
        let stats = merge_into_coverage_index(&mut idx, &hits, &sample_tests());
        assert_eq!(stats.matched_hits, 3);
        assert_eq!(stats.unmatched_hits, 0);
        assert_eq!(stats.spans_stored, 1);
        let spans = &idx.spans_by_file[&RepoRelPath::parse("src/routes.py").unwrap()];
        assert_eq!(spans[0].start_line, 10);
        assert_eq!(spans[0].end_line, 12);
    }

    #[test]
    fn parses_lcov_and_istanbul_and_go_coverprofile() {
        let lcov = "TN:creates album via HTTP\nSF:server/src/albums.ts\nDA:40,1\nDA:41,0\nDA:42,3\nend_of_record\n";
        let lcov_hits = parse_lcov(lcov, None).unwrap();
        assert_eq!(lcov_hits.len(), 2);

        let istanbul = r#"[{
            "test": "creates album via HTTP",
            "files": { "server/src/albums.ts": [41] }
        }]"#;
        let ist_hits = parse_istanbul_per_test_json(istanbul).unwrap();
        assert_eq!(ist_hits.len(), 1);

        let go_cov = "mode: set\nexample.com/demo/pkg/api/handler.go:15.1,18.2 3 1\nexample.com/demo/pkg/api/handler.go:20.1,22.2 2 0\n";
        let go_hits =
            parse_go_coverprofile(go_cov, "TestAlbumHandler", Some("example.com/demo")).unwrap();
        assert_eq!(go_hits.len(), 1);
        assert_eq!(go_hits[0].file.as_str(), "pkg/api/handler.go");
        assert_eq!((go_hits[0].start_line, go_hits[0].end_line), (15, 18));

        let mut all_hits = Vec::new();
        all_hits.extend(lcov_hits);
        all_hits.extend(ist_hits);
        all_hits.extend(go_hits);
        let mut idx = CoverageIndex::default();
        let stats = merge_into_coverage_index(&mut idx, &all_hits, &sample_tests());
        assert_eq!(stats.matched_hits, 4);
        assert_eq!(stats.files_indexed, 2);
        // Lines 40, 41, 42 on server/src/albums.ts compact into a single span 40..=42!
        let ts_spans = &idx.spans_by_file[&RepoRelPath::parse("server/src/albums.ts").unwrap()];
        assert_eq!(ts_spans.len(), 1);
        assert_eq!((ts_spans[0].start_line, ts_spans[0].end_line), (40, 42));
    }
}
