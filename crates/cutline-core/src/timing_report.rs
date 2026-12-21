use quick_xml::Reader;
use quick_xml::events::Event;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TimingParseError {
    #[error("invalid JUnit XML: {0}")]
    InvalidJunit(String),
    #[error("invalid CTRF JSON: {0}")]
    InvalidCtrf(String),
    #[error("invalid Go test JSON stream: {0}")]
    InvalidGoJson(String),
}

/// Normalised per-test execution timing record reused by adapters and future `shard`/`filter` modules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TimingRecord {
    pub test_name: String,
    pub classname: Option<String>,
    pub duration_ms: u64,
    pub failed: bool,
}

/// Parses standard JUnit XML `<testcase>` elements into normalised `TimingRecord`s.
pub fn parse_junit_xml(xml: &str) -> Result<Vec<TimingRecord>, TimingParseError> {
    let mut reader = Reader::from_str(xml);
    let mut records = Vec::new();
    let mut current: Option<TimingRecord> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref elem)) if elem.name().as_ref() == b"testcase" => {
                current = Some(extract_testcase_attrs(elem)?);
            }
            Ok(Event::Empty(ref elem)) if elem.name().as_ref() == b"testcase" => {
                records.push(extract_testcase_attrs(elem)?);
            }
            Ok(Event::Start(ref elem)) | Ok(Event::Empty(ref elem))
                if matches!(elem.name().as_ref(), b"failure" | b"error") =>
            {
                if let Some(rec) = current.as_mut() {
                    rec.failed = true;
                }
            }
            Ok(Event::End(ref elem)) if elem.name().as_ref() == b"testcase" => {
                if let Some(rec) = current.take() {
                    records.push(rec);
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(TimingParseError::InvalidJunit(err.to_string())),
            _ => {}
        }
    }
    Ok(records)
}

fn extract_testcase_attrs(
    elem: &quick_xml::events::BytesStart<'_>,
) -> Result<TimingRecord, TimingParseError> {
    let mut name = String::new();
    let mut classname = None;
    let mut duration_ms = 0u64;

    for attr in elem.attributes() {
        let attr = attr.map_err(|err| TimingParseError::InvalidJunit(err.to_string()))?;
        let val = attr
            .unescape_value()
            .map_err(|err| TimingParseError::InvalidJunit(err.to_string()))?;
        match attr.key.as_ref() {
            b"name" => name = val.into_owned(),
            b"classname" => classname = Some(val.into_owned()),
            b"time" => {
                if let Ok(seconds) = val.parse::<f64>()
                    && seconds.is_finite()
                    && seconds >= 0.0
                {
                    duration_ms = (seconds * 1000.0).round() as u64;
                }
            }
            _ => {}
        }
    }

    Ok(TimingRecord {
        test_name: name,
        classname,
        duration_ms,
        failed: false,
    })
}

#[derive(Deserialize)]
struct CtrfDocument {
    results: CtrfResults,
}

#[derive(Deserialize)]
struct CtrfResults {
    tests: Vec<CtrfTest>,
}

#[derive(Deserialize)]
struct CtrfTest {
    name: String,
    suite: Option<String>,
    duration: u64,
    status: String,
}

/// Parses Common Test Report Format (CTRF) JSON into normalised `TimingRecord`s.
pub fn parse_ctrf_json(json: &str) -> Result<Vec<TimingRecord>, TimingParseError> {
    let doc: CtrfDocument =
        serde_json::from_str(json).map_err(|err| TimingParseError::InvalidCtrf(err.to_string()))?;
    Ok(doc
        .results
        .tests
        .into_iter()
        .map(|t| TimingRecord {
            test_name: t.name,
            classname: t.suite,
            duration_ms: t.duration,
            failed: t.status.eq_ignore_ascii_case("failed"),
        })
        .collect())
}

#[derive(Deserialize)]
struct GoTestEvent {
    #[serde(rename = "Action")]
    action: String,
    #[serde(rename = "Package")]
    package: Option<String>,
    #[serde(rename = "Test")]
    test: Option<String>,
    #[serde(rename = "Elapsed")]
    elapsed: Option<f64>,
}

/// Parses `go test -json` NDJSON output into normalised `TimingRecord`s.
pub fn parse_go_test_json(ndjson: &str) -> Result<Vec<TimingRecord>, TimingParseError> {
    let mut records = Vec::new();
    for line in ndjson.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let evt: GoTestEvent = serde_json::from_str(trimmed)
            .map_err(|err| TimingParseError::InvalidGoJson(err.to_string()))?;
        if matches!(evt.action.as_str(), "pass" | "fail")
            && let Some(test_name) = evt.test
        {
            let secs = evt.elapsed.unwrap_or(0.0).max(0.0);
            records.push(TimingRecord {
                test_name,
                classname: evt.package,
                duration_ms: (secs * 1000.0).round() as u64,
                failed: evt.action == "fail",
            });
        }
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_junit_pass_and_failure() {
        let xml = r#"
        <testsuite name="unit">
          <testcase classname="math" name="test_square" time="0.012"/>
          <testcase classname="math" name="test_sqrt" time="1.25">
            <failure message="boom"/>
          </testcase>
        </testsuite>"#;
        let recs = parse_junit_xml(xml).unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].duration_ms, 12);
        assert!(!recs[0].failed);
        assert_eq!(recs[1].duration_ms, 1250);
        assert!(recs[1].failed);
    }

    #[test]
    fn parses_ctrf_json() {
        let json = r#"{"results":{"tests":[{"name":"album test","suite":"album.spec.ts","duration":42,"status":"passed"}]}}"#;
        let recs = parse_ctrf_json(json).unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].duration_ms, 42);
        assert!(!recs[0].failed);
    }
}
