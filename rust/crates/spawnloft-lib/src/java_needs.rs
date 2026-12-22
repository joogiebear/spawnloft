//! Which Java a Minecraft version needs, read from the sources' own data: Mojang's file for the
//! version (`javaVersion.majorVersion`) for every server type, and PaperMC's version page
//! (`java.version.minimum`) for Paper and Folia. [`java::required_major`] stays the answer when
//! neither can be had, and the floor under any answer they give.
//!
//! Answers are kept in `<data root>/cache/java-needs.json`, one entry per Minecraft version and
//! source. A released version's requirement never changes, so an entry is kept for good.
//!
//! Only creating or updating a server asks upstream ([`needs_for`]); those steps already go to
//! the same hosts for the jar. Starting a server, the server list and the doctor read what is
//! saved or the rule ([`known`]), so a start never waits on the network. The version picker asks
//! about its newest release only ([`for_picker`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::client::meta::{self, FetchJson};
use crate::client::paths::Paths;
use crate::failure::Failure;
use crate::{java, js};

/// How long one upstream question may take before the rule answers instead.
pub const LIMIT: Duration = Duration::from_secs(5);
/// After a question failed, how long before the same one is asked again in this process.
const RETRY_AFTER_MS: f64 = 10.0 * 60.0 * 1000.0;
/// The range an upstream number must fall in to be believed.
const LOWEST: u64 = 8;
const HIGHEST: u64 = 99;

const PAPERMC: &str = "https://fill.papermc.io/v3/projects";
/// Where the manifest's version files live; a file elsewhere is not read.
const MOJANG_HOSTS: [&str; 2] = [
    "https://piston-meta.mojang.com/",
    "https://launchermeta.mojang.com/",
];

/// `<data root>/cache/java-needs.json`.
pub fn cache_file(data_root: &str) -> PathBuf {
    Path::new(data_root).join("cache").join("java-needs.json")
}

/// A whole number from 8 to 99, and nothing else: not 7, 100, 21.5 or "25".
fn accept(v: Option<&Value>) -> Option<u32> {
    let n = v?.as_u64()?;
    (LOWEST..=HIGHEST)
        .contains(&n)
        .then(|| u32::try_from(n).ok())
        .flatten()
}

fn read_all(data_root: &str) -> Map<String, Value> {
    match std::fs::read(cache_file(data_root))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// The highest believable answer saved for `mc`, from any source.
fn saved_in(all: &Map<String, Value>, mc: &str) -> Option<u32> {
    match all.get(mc) {
        Some(Value::Object(by_source)) => by_source.values().filter_map(|v| accept(Some(v))).max(),
        _ => None,
    }
}

/// The rule's answer raised by any upstream one, never lowered.
fn combine(rule: Option<u32>, answers: impl IntoIterator<Item = Option<u32>>) -> Option<u32> {
    answers.into_iter().flatten().chain(rule).max()
}

fn trimmed(mc: Option<&str>) -> Option<&str> {
    Some(js::trim(mc?)).filter(|m| !m.is_empty())
}

/// The saved answer or the rule, with no network: what a start, the server list and the doctor
/// use.
pub fn known(data_root: &str, mc: Option<&str>) -> Option<u32> {
    let rule = java::required_major(mc);
    let Some(mc) = trimmed(mc) else { return rule };
    combine(rule, [saved_in(&read_all(data_root), mc)])
}

/// [`known`] for the data root this process uses.
pub fn known_here(mc: Option<&str>) -> Option<u32> {
    known(&crate::paths::resolve_data_root().to_string_lossy(), mc)
}

// When a question last failed in this process, by data root, source and version.
static FAILED: Mutex<Option<HashMap<String, f64>>> = Mutex::new(None);

fn failed_recently(key: &str) -> bool {
    let now = crate::util::now();
    FAILED
        .lock()
        .ok()
        .and_then(|g| g.as_ref().and_then(|m| m.get(key).copied()))
        .is_some_and(|at| now - at < RETRY_AFTER_MS)
}

fn note_failure(key: &str) {
    if let Ok(mut g) = FAILED.lock() {
        g.get_or_insert_with(HashMap::new)
            .insert(key.to_string(), crate::util::now());
    }
}

/// The real question: one JSON document within [`LIMIT`].
pub fn fetch_within_limit(url: &str, label: &str) -> Result<Value, Failure> {
    crate::download::fetch_json_within(url, label, LIMIT)
}

/// Mojang's answer: the version's file, found through the version manifest (the client's cached
/// copy when it lists the version, a fresh one otherwise).
fn ask_mojang(data_root: &str, mc: &str, fetch: FetchJson<'_>) -> Option<u32> {
    let paths = Paths::under(data_root);
    let find = |manifest: &Value| -> Option<String> {
        manifest
            .get("versions")?
            .as_array()?
            .iter()
            .find(|v| v.get("id").and_then(Value::as_str) == Some(mc))
            .and_then(|v| v.get("url"))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let url = meta::fetch_manifest(&paths, false, fetch)
        .ok()
        .and_then(|m| find(&m))
        .or_else(|| {
            meta::fetch_manifest(&paths, true, fetch)
                .ok()
                .and_then(|m| find(&m))
        })?;
    if !MOJANG_HOSTS.iter().any(|h| url.starts_with(h)) {
        return None;
    }
    let file = fetch(&url, &format!("the metadata for {mc}")).ok()?;
    accept(file.get("javaVersion").and_then(|j| j.get("majorVersion")))
}

/// PaperMC's answer for Paper or Folia.
fn ask_papermc(project: &str, mc: &str, fetch: FetchJson<'_>) -> Option<u32> {
    let url = format!(
        "{PAPERMC}/{project}/versions/{}",
        crate::client::harness_index::encode_uri_component(mc)
    );
    let page = fetch(&url, "the PaperMC API").ok()?;
    accept(
        page.get("version")
            .and_then(|v| v.get("java"))
            .and_then(|j| j.get("version"))
            .and_then(|v| v.get("minimum")),
    )
}

/// Which Java `mc` needs on `software` (a jar id such as `paper`, `purpur` or `vanilla`):
/// saved answers, then upstream for any source not yet saved, then the rule. Never an error: a
/// source that is offline, slow or answers nonsense is skipped and the rule decides.
pub fn needs_for(data_root: &str, mc: Option<&str>, software: &str) -> Option<u32> {
    needs_for_with(data_root, mc, software, &fetch_within_limit)
}

/// [`needs_for`] with the fetch given, for tests.
pub fn needs_for_with(
    data_root: &str,
    mc: Option<&str>,
    software: &str,
    fetch: FetchJson<'_>,
) -> Option<u32> {
    let rule = java::required_major(mc);
    let Some(mc) = trimmed(mc) else { return rule };
    if !crate::client::version::is_safe_version_id(mc) {
        return rule;
    }
    let mut all = read_all(data_root);
    let mut entry = match all.get(mc) {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let mut sources = vec!["mojang"];
    if matches!(software, "paper" | "folia") {
        sources.push(software);
    }
    let mut learned = false;
    for source in sources {
        if accept(entry.get(source)).is_some() {
            continue;
        }
        let key = format!("{data_root}\u{0}{source}\u{0}{mc}");
        if failed_recently(&key) {
            continue;
        }
        let answer = if source == "mojang" {
            ask_mojang(data_root, mc, fetch)
        } else {
            ask_papermc(source, mc, fetch)
        };
        match answer {
            Some(n) => {
                entry.insert(source.into(), json!(n));
                learned = true;
            }
            None => note_failure(&key),
        }
    }
    let answer = combine(rule, entry.values().map(|v| accept(Some(v))));
    if learned {
        all.insert(mc.to_string(), Value::Object(entry));
        // a cache that cannot be written only means asking again next time
        let _ = crate::fsx::write_json(&cache_file(data_root), &Value::Object(all));
    }
    answer
}

/// [`needs_for`] for the data root this process uses.
pub fn needs_for_here(mc: Option<&str>, software: &str) -> Option<u32> {
    needs_for(&crate::paths::resolve_data_root().to_string_lossy(), mc, software)
}

/// What the version picker shows beside each version. Asking about hundreds of versions is out,
/// so only the newest release is asked about upstream; every other version takes its saved
/// answer or the rule, raised to the highest answer saved for any version at or below it. Java
/// requirements have only ever gone up between versions, which is what makes one question enough.
pub fn for_picker(data_root: &str, versions: &[&str]) -> Vec<Option<u32>> {
    for_picker_with(data_root, versions, &fetch_within_limit)
}

/// [`for_picker`] with the fetch given, for tests.
pub fn for_picker_with(data_root: &str, versions: &[&str], fetch: FetchJson<'_>) -> Vec<Option<u32>> {
    let releases = versions
        .iter()
        .copied()
        .filter(|v| java::required_major(Some(v)).is_some());
    let newest = releases.max_by(|a, b| crate::upgrade::compare_mc_versions(a, b).cmp(&0));
    if let Some(newest) = newest {
        needs_for_with(data_root, Some(newest), "", fetch);
    }
    let all = read_all(data_root);
    let floors: Vec<(&str, u32)> = all
        .keys()
        .filter(|k| java::required_major(Some(k)).is_some())
        .filter_map(|k| saved_in(&all, k).map(|n| (k.as_str(), n)))
        .collect();
    versions
        .iter()
        .map(|v| {
            let rule = java::required_major(Some(v));
            let own = trimmed(Some(v)).and_then(|m| saved_in(&all, m));
            let floor = rule.and_then(|_| {
                floors
                    .iter()
                    .filter(|(k, _)| crate::upgrade::compare_mc_versions(k, js::trim(v)) <= 0)
                    .map(|(_, n)| *n)
                    .max()
            });
            combine(rule, [own, floor])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp(tag: &str) -> String {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "sl-java-needs-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.to_string_lossy().into_owned()
    }

    const VERSION_URL: &str = "https://piston-meta.mojang.com/v1/packages/abc/";

    /// A fake upstream: Mojang lists `mojang` versions with their Java, PaperMC `paper` ones.
    fn upstream(
        mojang: Vec<(&'static str, Value)>,
        paper: Vec<(&'static str, Value)>,
    ) -> impl Fn(&str, &str) -> Result<Value, Failure> + Sync {
        move |url: &str, _label: &str| {
            if url == meta::MANIFEST_URL {
                let versions: Vec<Value> = mojang
                    .iter()
                    .map(|(id, _)| json!({ "id": id, "type": "release", "url": format!("{VERSION_URL}{id}.json") }))
                    .collect();
                return Ok(json!({ "versions": versions }));
            }
            if let Some(file) = url.strip_prefix(VERSION_URL) {
                let id = file.trim_end_matches(".json");
                if let Some((_, j)) = mojang.iter().find(|(m, _)| *m == id) {
                    return Ok(json!({ "id": id, "javaVersion": { "majorVersion": j } }));
                }
            }
            if let Some(rest) = url.strip_prefix(&format!("{PAPERMC}/paper/versions/")) {
                if let Some((_, j)) = paper.iter().find(|(m, _)| *m == rest) {
                    return Ok(json!({ "version": { "id": rest, "java": { "version": { "minimum": j } } } }));
                }
                return Err(Failure::user("the PaperMC API answered 404"));
            }
            Err(Failure::user(format!("could not reach {url}")))
        }
    }

    fn offline(_: &str, label: &str) -> Result<Value, Failure> {
        Err(Failure::user(format!("could not reach {label}: ENOTFOUND")))
    }

    #[test]
    fn saved_then_upstream_then_rule() {
        // the rule alone, offline and with nothing saved
        let d = temp("order");
        assert_eq!(needs_for_with(&d, Some("26.4.1"), "paper", &offline), Some(25));
        assert!(!cache_file(&d).exists(), "nothing learned, nothing saved");

        // upstream raises the rule and is saved, per source
        let up = upstream(vec![("27.1", json!(29))], vec![("27.1", json!(30))]);
        assert_eq!(needs_for_with(&d, Some("27.1"), "purpur", &up), Some(29));
        assert_eq!(needs_for_with(&d, Some("27.1"), "paper", &up), Some(30));
        let saved: Value = serde_json::from_slice(&std::fs::read(cache_file(&d)).unwrap()).unwrap();
        assert_eq!(saved["27.1"], json!({ "mojang": 29, "paper": 30 }));

        // a saved answer is used with the network gone, by a start and by a create
        assert_eq!(known(&d, Some("27.1")), Some(30));
        assert_eq!(known(&d, Some(" 27.1 ")), Some(30));
        assert_eq!(needs_for_with(&d, Some("27.1"), "paper", &offline), Some(30));
        // nothing saved: the rule
        assert_eq!(known(&d, Some("1.20.4")), Some(17));
        assert_eq!(known(&d, None), None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn snapshots_get_mojangs_answer() {
        let d = temp("snap");
        let up = upstream(
            vec![("26.5-snapshot-1", json!(25)), ("25w14a", json!(21))],
            vec![],
        );
        assert_eq!(java::required_major(Some("25w14a")), None);
        assert_eq!(needs_for_with(&d, Some("25w14a"), "vanilla", &up), Some(21));
        assert_eq!(
            needs_for_with(&d, Some("26.5-snapshot-1"), "vanilla", &up),
            Some(25)
        );
        assert_eq!(known(&d, Some("25w14a")), Some(21));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn nonsense_and_lower_answers_are_ignored() {
        let d = temp("guard");
        let up = upstream(
            vec![
                ("1.21.4", json!(7)),
                ("1.21.5", json!(100)),
                ("1.21.6", json!(21.5)),
                ("1.21.7", json!("25")),
                ("26.1", json!(21)),
            ],
            vec![],
        );
        for v in ["1.21.4", "1.21.5", "1.21.6", "1.21.7"] {
            assert_eq!(needs_for_with(&d, Some(v), "vanilla", &up), Some(21), "{v}");
        }
        // 21 is a whole number in range, but below the rule's 25: the rule stands
        assert_eq!(needs_for_with(&d, Some("26.1"), "vanilla", &up), Some(25));
        assert_eq!(known(&d, Some("26.1")), Some(25));
        // a hand-edited cache cannot lower the rule either
        std::fs::write(cache_file(&d), r#"{"26.2":{"mojang":8},"26.3":{"mojang":"x"}}"#).unwrap();
        assert_eq!(known(&d, Some("26.2")), Some(25));
        assert_eq!(known(&d, Some("26.3")), Some(25));
        std::fs::write(cache_file(&d), "not json").unwrap();
        assert_eq!(known(&d, Some("26.3")), Some(25));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_version_file_off_mojangs_hosts_is_not_read() {
        let d = temp("host");
        let fetch = |url: &str, _: &str| -> Result<Value, Failure> {
            if url == meta::MANIFEST_URL {
                return Ok(
                    json!({ "versions": [{ "id": "27.1", "url": "https://evil.example/27.1.json" }] }),
                );
            }
            Ok(json!({ "javaVersion": { "majorVersion": 99 } }))
        };
        assert_eq!(needs_for_with(&d, Some("27.1"), "vanilla", &fetch), Some(25));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_unsafe_id_never_reaches_a_url() {
        let d = temp("unsafe");
        let fetch = |url: &str, _: &str| -> Result<Value, Failure> { panic!("asked {url}") };
        assert_eq!(needs_for_with(&d, Some("../26.1"), "paper", &fetch), None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_failed_question_is_not_asked_again_at_once() {
        let d = temp("retry");
        let asked = AtomicUsize::new(0);
        let fetch = |_: &str, label: &str| -> Result<Value, Failure> {
            asked.fetch_add(1, Ordering::SeqCst);
            Err(Failure::user(format!("could not reach {label}")))
        };
        needs_for_with(&d, Some("26.4.1"), "paper", &fetch);
        let first = asked.load(Ordering::SeqCst);
        assert!(first > 0);
        needs_for_with(&d, Some("26.4.1"), "paper", &fetch);
        assert_eq!(asked.load(Ordering::SeqCst), first);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_picker_asks_about_the_newest_release_and_older_ones_follow() {
        let d = temp("picker");
        // 26.5 is newer than every saved answer and must not be lowered by them; 27.1 and 27.2
        // are past the rule's knowledge
        let up = upstream(vec![("27.2", json!(29)), ("27.1", json!(29))], vec![]);
        let asked = ["27.2", "27.1", "26.4.1", "1.21.11", "1.20.4", "25w14a"];
        assert_eq!(
            for_picker_with(&d, &asked, &up),
            [Some(29), Some(25), Some(25), Some(21), Some(17), None]
        );
        // a later create of 27.1 saves its answer, and the list follows it
        needs_for_with(&d, Some("27.1"), "vanilla", &up);
        assert_eq!(
            for_picker_with(&d, &["27.1.1", "27.1", "27.0"], &offline),
            [Some(29), Some(29), Some(25)]
        );
        std::fs::remove_dir_all(&d).unwrap();
    }
}
