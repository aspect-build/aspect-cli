//! The gauges published after each archive: the current
//! archive's size, and how many generations have outlived the bucket's
//! cleanup. They go over OTLP/HTTP JSON to the runner's OpenTelemetry
//! collector, which forwards them to Prometheus on both clouds, where the
//! `WarmingArchiveCleanupOverdue` alert reads
//! `workflows_warming_overdue_generations`.
//!
//! The names, attributes and payload shape must stay as they are: the
//! Prometheus exporter derives the series names from them, and no unit is
//! declared because the exporter would append it to the name.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::store::lifecycle::{MarkStyle, ModifiedObject};
use crate::stored_cli;

pub const ARCHIVE_SIZE_METRIC: &str = "workflows.warming.archive_size_bytes";
pub const OVERDUE_METRIC: &str = "workflows.warming.overdue_generations";

/// Grace counted from the moment a generation is marked: the lifecycle rule
/// deletes it a day later, and both clouds evaluate their rules
/// asynchronously and can lag another day.
pub const OVERDUE_AFTER: Duration = Duration::from_secs(3 * 24 * 60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArchiveMetrics {
    /// Bytes under the current generation's prefix, not counting the CLI
    /// stored there.
    pub size_bytes: u64,
    /// Generations no pointer names and that are past [`OVERDUE_AFTER`];
    /// `None` when a tag-marking store gives no cadence to place the grace by
    /// (see [`measure`]). Not 0: older unmarked generations may still exist.
    pub overdue_generations: Option<u64>,
}

/// Measures the bucket from a listing of `archives/`, after the pointers
/// advanced to `current` from `previous` and `marked` was marked. `None`
/// when the listing is empty.
///
/// Generations are compared by their newest object, to the second. A
/// rename-marked generation's newest object is its mark, so its grace runs
/// from its timestamp. Tagging leaves the timestamp at the write, and a
/// generation is marked two archives after it is written, so on such a
/// store the grace starts two cadences (the gap between the current and
/// previous generations) late.
pub fn measure(
    listing: &[ModifiedObject],
    style: MarkStyle,
    current: &str,
    previous: Option<&str>,
    marked: Option<&str>,
    now: SystemTime,
) -> Option<ArchiveMetrics> {
    if listing.is_empty() {
        return None;
    }
    let generation = |version: &str| format!("warming-{version}");
    let current = generation(current);
    let previous = previous.map(generation);
    let marked = marked.map(generation);

    let mut newest: HashMap<&str, u64> = HashMap::new();
    let mut size_bytes = 0;
    for object in listing {
        let mut parts = object.info.key.split('/');
        let name = parts.nth(1).unwrap_or_default();
        let stamp = unix_seconds(object.last_modified);
        let entry = newest.entry(name).or_insert(stamp);
        *entry = (*entry).max(stamp);
        let file = parts.next().unwrap_or_default();
        if name == current && file != stored_cli::BINARY && file != stored_cli::METADATA {
            size_bytes += object.info.size;
        }
    }

    let now = unix_seconds(now);
    let grace = OVERDUE_AFTER.as_secs();
    let cutoff = match style {
        MarkStyle::Rename => Some(now.saturating_sub(grace)),
        MarkStyle::Tag => cadence(&newest, &current, previous.as_deref())
            .map(|cadence| now.saturating_sub(grace + 2 * cadence)),
    };
    let overdue_generations = cutoff.map(|cutoff| {
        newest
            .iter()
            .filter(|(name, _)| {
                **name != current
                    && Some(**name) != previous.as_deref()
                    && Some(**name) != marked.as_deref()
            })
            .filter(|(_, stamp)| **stamp < cutoff)
            .count() as u64
    });
    Some(ArchiveMetrics {
        size_bytes,
        overdue_generations,
    })
}

/// The gap between the current and previous generations, when both are
/// listed and the current one is newer.
fn cadence(newest: &HashMap<&str, u64>, current: &str, previous: Option<&str>) -> Option<u64> {
    let current_at = newest.get(current)?;
    let previous_at = newest.get(previous?)?;
    current_at.checked_sub(*previous_at).filter(|c| *c > 0)
}

fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The OTLP/HTTP JSON request body, without the overdue gauge when it was
/// not measured. `instance` keeps each runner's series
/// apart, since the AWS runner pipeline applies no resource detection of its
/// own; `warming_set` is a data point attribute because the GCP collector
/// keeps only an allowlist of resource attributes.
pub fn otlp_payload(
    metrics: &ArchiveMetrics,
    warming_set: &str,
    instance: &str,
    now: SystemTime,
) -> Value {
    let time = format!("{}000000000", unix_seconds(now));
    let gauge = |name: &str, value: u64| {
        json!({
            "name": name,
            "gauge": {
                "dataPoints": [{
                    "timeUnixNano": time,
                    "asInt": value.to_string(),
                    "attributes": [{"key": "warming_set", "value": {"stringValue": warming_set}}],
                }],
            },
        })
    };
    let mut gauges = vec![gauge(ARCHIVE_SIZE_METRIC, metrics.size_bytes)];
    if let Some(overdue) = metrics.overdue_generations {
        gauges.push(gauge(OVERDUE_METRIC, overdue));
    }
    json!({
        "resourceMetrics": [{
            "resource": {
                "attributes": [
                    {"key": "service.name", "value": {"stringValue": "runner"}},
                    {"key": "service.instance.id", "value": {"stringValue": instance}},
                ],
            },
            "scopeMetrics": [{"metrics": gauges}],
        }],
    })
}

const PUBLISH_ATTEMPTS: u32 = 3;
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(10);

/// Posts `payload` to the collector at `url`. The endpoint is loopback, so
/// requests bypass any proxy, and two short retries of a timeout or a
/// transient status are the whole budget of a best-effort publish.
pub async fn publish(url: &str, payload: &Value) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(PUBLISH_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let body = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
    let mut last_error = String::new();
    for attempt in 0..PUBLISH_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await;
        }
        let sent = client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.clone())
            .send()
            .await;
        match sent {
            Ok(response) if response.status().is_success() => return Ok(()),
            Ok(response) => {
                let status = response.status();
                last_error = format!("{url}: HTTP {status}");
                if !matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504) {
                    break;
                }
            }
            Err(e) => {
                last_error = format!("{url}: {e}");
                if !e.is_timeout() {
                    break;
                }
            }
        }
    }
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    use super::*;
    use crate::store::ObjectInfo;

    const DAY: u64 = 24 * 60 * 60;
    const NOW: u64 = 1_800_000_000;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn object(key: &str, size: u64, secs: u64) -> ModifiedObject {
        ModifiedObject {
            info: ObjectInfo {
                key: key.into(),
                size,
            },
            last_modified: at(secs),
        }
    }

    /// Five daily generations, 500 to 900, plus a mark of 300 and a
    /// leftover 100 that cleanup never deleted.
    fn listing() -> Vec<ModifiedObject> {
        let mut objects = vec![
            object(
                "archives/warming-100/00.tar.zst-DeleteMark",
                1,
                NOW - 30 * DAY,
            ),
            object(
                "archives/warming-300/00.tar.zst-DeleteMark",
                1,
                NOW - 2 * DAY,
            ),
        ];
        for (index, version) in [500, 600, 700, 800, 900].into_iter().enumerate() {
            let written = NOW - (4 - index as u64) * DAY;
            objects.push(object(
                &format!("archives/warming-{version}/00.tar.zst"),
                10,
                written,
            ));
            objects.push(object(
                &format!("archives/warming-{version}/manifest.json.zst"),
                1,
                written - 60,
            ));
        }
        objects
    }

    #[test]
    fn renames_age_from_the_newest_object() {
        let metrics = measure(
            &listing(),
            MarkStyle::Rename,
            "900",
            Some("800"),
            Some("700"),
            at(NOW),
        )
        .unwrap();
        // 900 is current, 800 previous and 700 just marked. The cutoff is
        // three days back: 100 and 500 are older, 600 is exactly that old.
        assert_eq!(
            metrics,
            ArchiveMetrics {
                size_bytes: 11,
                overdue_generations: Some(2)
            }
        );
    }

    #[test]
    fn the_stored_cli_is_not_archive_size() {
        let mut objects = listing();
        for name in [stored_cli::BINARY, stored_cli::METADATA] {
            objects.push(object(&format!("archives/warming-900/{name}"), 1000, NOW));
        }
        let metrics = measure(&objects, MarkStyle::Rename, "900", None, None, at(NOW)).unwrap();
        assert_eq!(metrics.size_bytes, 11);
    }

    #[test]
    fn tags_age_from_two_cadences_after_the_write() {
        // The cadence is one day, so the cutoff is five days back: 100 only,
        // where a rename-marking store would count 500 too.
        let metrics = measure(
            &listing(),
            MarkStyle::Tag,
            "900",
            Some("800"),
            Some("700"),
            at(NOW),
        )
        .unwrap();
        assert_eq!(metrics.overdue_generations, Some(1));
        let later = measure(
            &listing(),
            MarkStyle::Tag,
            "900",
            Some("800"),
            Some("700"),
            at(NOW + 2 * DAY),
        )
        .unwrap();
        assert_eq!(later.overdue_generations, Some(2));
    }

    #[test]
    fn tags_without_a_cadence_measure_only_the_size() {
        for previous in [None, Some("42")] {
            assert_eq!(
                measure(&listing(), MarkStyle::Tag, "900", previous, None, at(NOW)),
                Some(ArchiveMetrics {
                    size_bytes: 11,
                    overdue_generations: None
                }),
                "previous {previous:?}"
            );
        }
        assert_eq!(
            measure(&[], MarkStyle::Rename, "900", None, None, at(NOW)),
            None
        );
    }

    #[test]
    fn payload_is_archive_sh_s() {
        let metrics = ArchiveMetrics {
            size_bytes: 1234,
            overdue_generations: Some(2),
        };
        let payload = otlp_payload(&metrics, "default", "i-0abc", at(1_700_000_000));
        let want: Value = serde_json::from_str(
            r#"{"resourceMetrics":[{"resource":{"attributes":[
                {"key":"service.name","value":{"stringValue":"runner"}},
                {"key":"service.instance.id","value":{"stringValue":"i-0abc"}}]},
              "scopeMetrics":[{"metrics":[
                {"name":"workflows.warming.archive_size_bytes","gauge":{"dataPoints":[{"timeUnixNano":"1700000000000000000","asInt":"1234","attributes":[{"key":"warming_set","value":{"stringValue":"default"}}]}]}},
                {"name":"workflows.warming.overdue_generations","gauge":{"dataPoints":[{"timeUnixNano":"1700000000000000000","asInt":"2","attributes":[{"key":"warming_set","value":{"stringValue":"default"}}]}]}}]}]}]}"#,
        )
        .unwrap();
        assert_eq!(payload, want);
    }

    #[test]
    fn payload_leaves_out_an_unmeasured_overdue_count() {
        let metrics = ArchiveMetrics {
            size_bytes: 1234,
            overdue_generations: None,
        };
        let payload = otlp_payload(&metrics, "default", "i-0abc", at(1_700_000_000));
        let names: Vec<&str> = payload["resourceMetrics"][0]["scopeMetrics"][0]["metrics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, [ARCHIVE_SIZE_METRIC]);
    }

    struct Request {
        line: String,
        content_type: String,
        body: String,
    }

    /// Answers each connection with the next status and returns the
    /// requests. Gives up after ten seconds without a connection, so a
    /// publish that never connects fails the test rather than hanging it.
    fn collector(statuses: Vec<u16>) -> (String, std::thread::JoinHandle<Vec<Request>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/v1/metrics", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for status in statuses {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(std::time::Instant::now() < deadline, "no request arrived");
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(e) => panic!("accept: {e}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let (mut length, mut content_type) = (0, String::new());
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    let header = header.trim_end();
                    if header.is_empty() {
                        break;
                    }
                    let (name, value) = header.split_once(": ").unwrap();
                    match name.to_ascii_lowercase().as_str() {
                        "content-length" => length = value.parse().unwrap(),
                        "content-type" => content_type = value.to_string(),
                        _ => {}
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                seen.push(Request {
                    line: line.trim_end().to_string(),
                    content_type,
                    body: String::from_utf8(body).unwrap(),
                });
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
            seen
        });
        (url, handle)
    }

    #[tokio::test]
    async fn publishes_json_and_retries_a_transient_status() {
        let (url, collector) = collector(vec![503, 200]);
        let payload = json!({"resourceMetrics": []});
        publish(&url, &payload).await.unwrap();
        let seen = collector.join().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1].line, "POST /v1/metrics HTTP/1.1");
        assert_eq!(seen[1].content_type, "application/json");
        assert_eq!(
            serde_json::from_str::<Value>(&seen[1].body).unwrap(),
            payload
        );
    }

    #[tokio::test]
    async fn a_refused_publish_is_not_retried() {
        let (url, collector) = collector(vec![400]);
        let error = publish(&url, &json!({})).await.unwrap_err();
        assert!(error.contains("HTTP 400"), "{error}");
        assert_eq!(collector.join().unwrap().len(), 1);
    }
}
