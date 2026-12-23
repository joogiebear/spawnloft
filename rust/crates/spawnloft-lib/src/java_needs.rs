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

/// The sources that speak for `software`: Mojang for every type, PaperMC too for its own.
fn sources_for(software: &str) -> Vec<&str> {
    let mut sources = vec!["mojang"];
    if matches!(software, "paper" | "folia") {
        sources.push(software);
    }
    sources
}

/// The highest believable answer saved for `mc` from the sources that speak for `software`, so
/// PaperMC's number never decides for a Vanilla or Purpur server.
fn saved_in(all: &Map<String, Value>, mc: &str, software: &str) -> Option<u32> {
    let Some(Value::Object(by_source)) = all.get(mc) else {
        return None;
    };
    sources_for(software)
        .into_iter()
        .filter_map(|s| accept(by_source.get(s)))
        .max()
}

/// The rule's answer raised by any upstream one, never lowered.
fn combine(rule: Option<u32>, answers: impl IntoIterator<Item = Option<u32>>) -> Option<u32> {
    answers.into_iter().flatten().chain(rule).max()
}

fn trimmed(mc: Option<&str>) -> Option<&str> {
    Some(js::trim(mc?)).filter(|m| !m.is_empty())
}

/// The saved answers, read once for many questions (a list of hundreds of versions).
#[derive(Debug, Clone, Default)]
pub struct Saved(Map<String, Value>);

impl Saved {
    pub fn read(data_root: &str) -> Saved {
        Saved(read_all(data_root))
    }

    /// The saved answer or the rule for `mc` on `software` (`""` when the type is not known:
    /// Mojang's answer alone).
    pub fn known(&self, mc: Option<&str>, software: &str) -> Option<u32> {
        let rule = java::required_major(mc);
        let Some(mc) = trimmed(mc) else { return rule };
        combine(rule, [saved_in(&self.0, mc, software)])
    }
}

/// The saved answer or the rule, with no network: what a start, the server list and the doctor
/// use.
pub fn known(data_root: &str, mc: Option<&str>, software: &str) -> Option<u32> {
    Saved::read(data_root).known(mc, software)
}

/// [`known`] for the data root this process uses.
pub fn known_here(mc: Option<&str>, software: &str) -> Option<u32> {
    known(&crate::paths::resolve_data_root().to_string_lossy(), mc, software)
}

/// The software a server record runs, as [`needs_for`] names it: its `loader`, else the prefix
/// of a jar SpawnLoft named.
pub fn software_of(inst: &crate::registry::Instance) -> String {
    match inst.get("loader").and_then(Value::as_str) {
        Some(l) if !l.is_empty() => l.to_string(),
        _ => crate::upgrade::parse_server_jar(inst.get("jar"))
            .map(|j| j.software.to_string())
            .unwrap_or_default(),
    }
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
    if held_by_the_rig() {
        return known(data_root, mc, software);
    }
    needs_for_with(data_root, mc, software, &fetch_within_limit)
}

/// The parity rig's test-hooks build asks nothing upstream when `SPAWNLOFT_TEST_NO_JAVA_NEEDS=1`:
/// the frozen Node records never made these requests or wrote the cache (declared difference
/// `java-needs-upstream`). This module's unit tests cover the questions and the cache.
fn held_by_the_rig() -> bool {
    cfg!(feature = "test-hooks") && std::env::var_os("SPAWNLOFT_TEST_NO_JAVA_NEEDS").is_some_and(|v| v == "1")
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
    let mut learned = false;
    for source in sources_for(software) {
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
    let answer = combine(
        rule,
        sources_for(software).into_iter().map(|s| accept(entry.get(s))),
    );
    if learned {
        // read again: another create may have saved answers while this one was asking
        all = read_all(data_root);
        let fresh = match all.get_mut(mc) {
            Some(Value::Object(m)) => m,
            _ => {
                all.insert(mc.to_string(), Value::Object(Map::new()));
                match all.get_mut(mc) {
                    Some(Value::Object(m)) => m,
                    _ => unreachable!("just inserted"),
                }
            }
        };
        for (k, v) in entry {
            fresh.insert(k, v);
        }
        // a cache that cannot be written only means asking again next time
        let _ = write_cache(data_root, &Value::Object(all));
    }
    answer
}

/// The cache written through a temp file of this writer's own and a rename, so two creates
/// saving at once never share a temp file and a reader never sees half a file.
fn write_cache(data_root: &str, all: &Value) -> std::io::Result<()> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let file = cache_file(data_root);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut text = serde_json::to_string_pretty(all).map_err(std::io::Error::other)?;
    text.push('\n');
    let tmp = file.with_extension(format!(
        "json.{}-{}.tmp",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    std::fs::write(&tmp, text)?;
    let done = crate::fsx::rename_over(&tmp, &file);
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// Where SpigotMC publishes each version's build file, `javaVersions` among it.
const SPIGOT_VERSIONS: &str = "https://hub.spigotmc.org/versions/";

/// The Java majors in a SpigotMC version file's `javaVersions`: two class-file versions, the
/// oldest and newest BuildTools accepts (65 is Java 21). Anything else is not believed.
pub fn parse_build_range(file: &Value) -> Option<(u32, u32)> {
    let pair = file.get("javaVersions")?.as_array()?;
    let [low, high] = pair.as_slice() else {
        return None;
    };
    let major = |v: &Value| {
        let n = v.as_u64()?.checked_sub(44)?;
        accept(Some(&json!(n)))
    };
    let (low, high) = (major(low)?, major(high)?);
    (low <= high).then_some((low, high))
}

/// The Java range BuildTools accepts to compile `mc` for `software`, from SpigotMC's version
/// file: `None` for anything but Spigot and CraftBukkit, when the jar is already built (no
/// build, so no cap), and when SpigotMC cannot be read (then BuildTools cannot be fetched
/// either, and says so itself). Not saved: SpigotMC has raised a version's cap after release.
pub fn build_range(jars_dir: &str, mc: Option<&str>, software: &str) -> Option<(u32, u32)> {
    if held_by_the_rig() {
        return None;
    }
    build_range_with(jars_dir, mc, software, &fetch_within_limit)
}

/// [`build_range`] with the fetch given, for tests.
pub fn build_range_with(
    jars_dir: &str,
    mc: Option<&str>,
    software: &str,
    fetch: FetchJson<'_>,
) -> Option<(u32, u32)> {
    if !matches!(software, "spigot" | "craftbukkit") {
        return None;
    }
    let mc = trimmed(mc)?;
    if !crate::client::version::is_safe_version_id(mc) {
        return None;
    }
    if Path::new(jars_dir).join(format!("{software}-{mc}.jar")).exists() {
        return None;
    }
    let url = format!(
        "{SPIGOT_VERSIONS}{}.json",
        crate::client::harness_index::encode_uri_component(mc)
    );
    parse_build_range(&fetch(&url, "hub.spigotmc.org").ok()?)
}

/// [`needs_for`] raised to the oldest Java BuildTools accepts, and the newest it accepts: what
/// a new server's Java is picked by.
pub fn needs_and_most(
    data_root: &str,
    jars_dir: &str,
    mc: Option<&str>,
    software: &str,
) -> (Option<u32>, Option<u32>) {
    let needs = needs_for(data_root, mc, software);
    match build_range(jars_dir, mc, software) {
        Some((low, high)) => (combine(needs, [Some(low)]), Some(high)),
        None => (needs, None),
    }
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
    if held_by_the_rig() {
        let offline = |_: &str, label: &str| -> Result<Value, Failure> {
            Err(Failure::user(format!("{label} is not asked in the parity rig")))
        };
        return for_picker_with(data_root, versions, &offline);
    }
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
        .filter_map(|k| saved_in(&all, k, "").map(|n| (k.as_str(), n)))
        .collect();
    versions
        .iter()
        .map(|v| {
            let rule = java::required_major(Some(v));
            let own = trimmed(Some(v)).and_then(|m| saved_in(&all, m, ""));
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
        assert_eq!(known(&d, Some("27.1"), "paper"), Some(30));
        assert_eq!(known(&d, Some(" 27.1 "), "folia"), Some(29));
        assert_eq!(needs_for_with(&d, Some("27.1"), "paper", &offline), Some(30));
        // PaperMC's number speaks for Paper only
        assert_eq!(known(&d, Some("27.1"), "purpur"), Some(29));
        assert_eq!(known(&d, Some("27.1"), ""), Some(29));
        // nothing saved: the rule
        assert_eq!(known(&d, Some("1.20.4"), "vanilla"), Some(17));
        assert_eq!(known(&d, None, "vanilla"), None);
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
        assert_eq!(known(&d, Some("25w14a"), "vanilla"), Some(21));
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
        assert_eq!(known(&d, Some("26.1"), "vanilla"), Some(25));
        // a hand-edited cache cannot lower the rule either
        std::fs::write(cache_file(&d), r#"{"26.2":{"mojang":8},"26.3":{"mojang":"x"}}"#).unwrap();
        assert_eq!(known(&d, Some("26.2"), "vanilla"), Some(25));
        assert_eq!(known(&d, Some("26.3"), "vanilla"), Some(25));
        std::fs::write(cache_file(&d), "not json").unwrap();
        assert_eq!(known(&d, Some("26.3"), "vanilla"), Some(25));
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
    fn a_save_keeps_what_another_create_saved_meanwhile() {
        let d = temp("merge");
        let root = d.clone();
        // while 27.1 is being asked about, another create saves 27.2
        let fetch = move |url: &str, label: &str| -> Result<Value, Failure> {
            if url == meta::MANIFEST_URL {
                write_cache(&root, &json!({ "27.2": { "mojang": 30 } })).unwrap();
                return Ok(
                    json!({ "versions": [{ "id": "27.1", "url": format!("{VERSION_URL}27.1.json") }] }),
                );
            }
            if url.starts_with(VERSION_URL) {
                return Ok(json!({ "javaVersion": { "majorVersion": 29 } }));
            }
            Err(Failure::user(format!("could not reach {label}")))
        };
        assert_eq!(needs_for_with(&d, Some("27.1"), "vanilla", &fetch), Some(29));
        assert_eq!(known(&d, Some("27.2"), "vanilla"), Some(30));
        assert_eq!(known(&d, Some("27.1"), "vanilla"), Some(29));
        let names = crate::fsx::readdir_names(&Path::new(&d).join("cache")).unwrap();
        assert_eq!(names, ["java-needs.json"], "no temp file left");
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

    #[test]
    fn spigots_java_range_is_read_from_its_version_file() {
        // javaVersions are class-file versions: 65 is Java 21
        assert_eq!(
            parse_build_range(&json!({ "javaVersions": [65, 68] })),
            Some((21, 24))
        );
        assert_eq!(
            parse_build_range(&json!({ "javaVersions": [52, 60] })),
            Some((8, 16))
        );
        assert_eq!(parse_build_range(&json!({ "name": "4647" })), None);
        assert_eq!(parse_build_range(&json!({ "javaVersions": [65] })), None);
        assert_eq!(parse_build_range(&json!({ "javaVersions": [68, 65] })), None);
        assert_eq!(parse_build_range(&json!({ "javaVersions": ["65", 68] })), None);
        assert_eq!(parse_build_range(&json!({ "javaVersions": [30, 68] })), None);

        let jars = temp("spigot-range");
        let asked = std::sync::Mutex::new(Vec::<String>::new());
        let hub = |url: &str, _: &str| -> Result<Value, Failure> {
            asked.lock().unwrap().push(url.to_string());
            match url {
                "https://hub.spigotmc.org/versions/1.21.4.json" => Ok(json!({ "javaVersions": [65, 68] })),
                _ => Err(Failure::user("hub.spigotmc.org answered 404")),
            }
        };
        assert_eq!(
            build_range_with(&jars, Some("1.21.4"), "spigot", &hub),
            Some((21, 24))
        );
        assert_eq!(
            build_range_with(&jars, Some(" 1.21.4 "), "craftbukkit", &hub),
            Some((21, 24))
        );
        // offline or unknown: no cap, BuildTools speaks for itself
        assert_eq!(build_range_with(&jars, Some("1.8.8"), "spigot", &hub), None);
        // nothing is asked for other software, odd versions, or a jar already built
        let before = asked.lock().unwrap().len();
        assert_eq!(build_range_with(&jars, Some("1.21.4"), "paper", &hub), None);
        assert_eq!(build_range_with(&jars, Some("../x"), "spigot", &hub), None);
        assert_eq!(build_range_with(&jars, None, "spigot", &hub), None);
        std::fs::write(Path::new(&jars).join("spigot-1.21.4.jar"), b"jar").unwrap();
        assert_eq!(build_range_with(&jars, Some("1.21.4"), "spigot", &hub), None);
        assert_eq!(asked.lock().unwrap().len(), before);
        // CraftBukkit's jar is its own
        assert_eq!(
            build_range_with(&jars, Some("1.21.4"), "craftbukkit", &hub),
            Some((21, 24))
        );
        let _ = std::fs::remove_dir_all(&jars);
    }
}
