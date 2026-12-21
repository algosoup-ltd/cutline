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
