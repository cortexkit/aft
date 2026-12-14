use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use aft_base::durability::{atomic_write, AtomicWriteDurability};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde::{Deserialize, Deserializer, Serialize};

use crate::tables::NpmSpec;

const DAY_MS: u64 = 86_400_000;

pub fn grace_cutoff(now: DateTime<Utc>, grace_days: u64) -> DateTime<Utc> {
    let ms = grace_days.saturating_mul(DAY_MS).min(i64::MAX as u64) as i64;
    now.checked_sub_signed(TimeDelta::milliseconds(ms))
        .unwrap_or(DateTime::<Utc>::MIN_UTC)
}

pub fn is_safe_version(version: &str) -> bool {
    !version.is_empty()
        // A tag must also be usable as a single URL path segment.
        && !matches!(version, "." | "..")
        && version.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
}

pub fn strip_tag_v(tag: &str) -> Option<&str> {
    let version = tag.strip_prefix('v').unwrap_or(tag);
    (is_safe_version(tag) && is_safe_version(version)).then_some(version)
}

#[derive(Debug, Eq, PartialEq)]
pub struct InvalidVersion(pub String);

impl fmt::Display for InvalidVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unsafe version/tag string {:?}: expected a single nonempty segment using [A-Za-z0-9._+-]", self.0)
    }
}

impl std::error::Error for InvalidVersion {}

pub fn validate_pin(pin: Option<&str>) -> Result<Option<&str>, InvalidVersion> {
    match pin.filter(|pin| !pin.is_empty()) {
        Some(pin) if !is_safe_version(pin) => Err(InvalidVersion(pin.to_owned())),
        pin => Ok(pin),
    }
}

/// Try the requested tag first. If it is absent, try the other `v` spelling.
pub fn tag_candidates(tag: &str) -> Result<Vec<String>, InvalidVersion> {
    if !is_safe_version(tag) {
        return Err(InvalidVersion(tag.to_owned()));
    }
    let alternate = match tag.strip_prefix('v') {
        Some(version) => version.to_owned(),
        None => format!("v{tag}"),
    };
    let mut candidates = vec![tag.to_owned()];
    if is_safe_version(&alternate) {
        candidates.push(alternate);
    }
    Ok(candidates)
}

impl NpmSpec {
    pub fn supports_version(self, version: &str) -> bool {
        self.supported_major.is_none_or(|major| {
            let version = version.trim();
            let version = version.strip_prefix('v').unwrap_or(version);
            let prefix = version.split('.').next().unwrap_or_default();
            prefix.bytes().all(|byte| byte.is_ascii_digit()) && prefix.parse::<u64>() == Ok(major)
        })
    }

    /// An otherwise usable installed version may stay while a pin is resolved.
    /// A pin permits an SDK out of its usual major only when it matches exactly.
    pub fn installed_version_allowed(self, version: &str, pin: Option<&str>) -> bool {
        is_safe_version(version) && (self.supports_version(version) || pin == Some(version))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct VersionCheck {
    pub last_checked: String,
    #[serde(default, deserialize_with = "optional_string")]
    pub latest_eligible: Option<String>,
    #[serde(
        rename = "graceDays",
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_u64"
    )]
    pub grace_days: Option<u64>,
}

fn optional_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(serde_json::Value::deserialize(deserializer)?
        .as_str()
        .map(str::to_owned))
}

fn optional_u64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    Ok(serde_json::Value::deserialize(deserializer)?.as_u64())
}

impl VersionCheck {
    pub fn npm(now: DateTime<Utc>, version: Option<&str>, grace_days: u64) -> Self {
        Self::new(now, version, grace_days)
    }

    pub fn github(now: DateTime<Utc>, tag: Option<&str>, grace_days: u64) -> Self {
        Self::new(now, tag, grace_days)
    }

    fn new(now: DateTime<Utc>, target: Option<&str>, grace_days: u64) -> Self {
        Self {
            last_checked: now.to_rfc3339_opts(SecondsFormat::Millis, true),
            latest_eligible: target.map(str::to_owned),
            grace_days: Some(grace_days),
        }
    }

    pub fn read(path: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(path).ok()?).ok()
    }

    /// Call only after a successful probe, under the package/repo lock.
    /// The npm caller must also verify that its settings have not changed since the probe began.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        atomic_write(
            path,
            &serde_json::to_vec_pretty(self)?,
            AtomicWriteDurability::None,
        )
    }

    pub fn recheck_at(&self, now: DateTime<Utc>, grace_days: u64) -> DateTime<Utc> {
        let Some(checked) = parse_time(&self.last_checked).filter(|checked| *checked <= now) else {
            return now;
        };
        let ms = grace_days.saturating_mul(DAY_MS).min(i64::MAX as u64) as i64;
        checked
            .checked_add_signed(TimeDelta::milliseconds(ms))
            .unwrap_or(DateTime::<Utc>::MAX_UTC)
    }

    pub fn github_cached_tag(&self, now: DateTime<Utc>, grace_days: u64) -> Option<&str> {
        if self.grace_days != Some(grace_days) {
            return None;
        }
        self.latest_eligible
            .as_deref()
            .filter(|tag| is_safe_version(tag) && now < self.recheck_at(now, grace_days))
    }

    /// A stale or legacy record can still indicate a prior safe policy decision,
    /// independently of whether that decision can be sent to npm now.
    pub fn prior_npm_decision(&self, spec: NpmSpec) -> Option<&str> {
        self.latest_eligible
            .as_deref()
            .filter(|version| is_safe_version(version) && spec.supports_version(version))
    }

    /// Registry-error fallback: age may differ, but the grace policy must not.
    pub fn npm_probe_fallback(&self, spec: NpmSpec, grace_days: u64) -> Option<&str> {
        (self.grace_days == Some(grace_days))
            .then(|| self.prior_npm_decision(spec))
            .flatten()
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum NpmTarget<'a> {
    Pinned(&'a str),
    Cached(&'a str),
    Probe,
}

pub fn npm_target<'a>(
    spec: NpmSpec,
    pin: Option<&'a str>,
    check: Option<&'a VersionCheck>,
    now: DateTime<Utc>,
    grace_days: u64,
) -> Result<NpmTarget<'a>, InvalidVersion> {
    if let Some(pin) = validate_pin(pin)? {
        return Ok(NpmTarget::Pinned(pin));
    }
    if let Some(check) = check.filter(|check| now < check.recheck_at(now, grace_days)) {
        if let Some(version) = check.npm_probe_fallback(spec, grace_days) {
            return Ok(NpmTarget::Cached(version));
        }
    }
    Ok(NpmTarget::Probe)
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct NpmPick<'a> {
    pub version: Option<&'a str>,
    pub blocked_by_grace: bool,
    pub outside_supported_range: bool,
}

/// Select by publication date, not semver order. `response` is the package's
/// registry document, whose `time` map also contains non-release timestamps.
pub fn pick_npm_version(
    response: &serde_json::Value,
    spec: NpmSpec,
    now: DateTime<Utc>,
    grace_days: u64,
) -> NpmPick<'_> {
    let cutoff = grace_cutoff(now, grace_days);
    let mut had_release = false;
    let mut had_supported = false;
    let mut best = None;
    if let Some(times) = response.get("time").and_then(serde_json::Value::as_object) {
        for (version, time) in times {
            if matches!(version.as_str(), "created" | "modified")
                || version.contains('-')
                || !is_safe_version(version)
            {
                continue;
            }
            let Some(published) = time.as_str().and_then(parse_time) else {
                continue;
            };
            had_release = true;
            if !spec.supports_version(version) {
                continue;
            }
            had_supported = true;
            if published <= cutoff && best.is_none_or(|(_, date)| published > date) {
                best = Some((version.as_str(), published));
            }
        }
    }
    NpmPick {
        version: best.map(|(version, _)| version),
        blocked_by_grace: had_supported && best.is_none(),
        outside_supported_range: had_release && !had_supported,
    }
}

#[derive(Debug, Deserialize)]
pub struct GithubAsset {
    pub name: String,
    #[serde(rename = "browser_download_url")]
    pub url: String,
    pub size: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct GithubRelease {
    #[serde(rename = "tag_name")]
    pub tag: String,
    pub published_at: Option<String>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub assets: Vec<GithubAsset>,
}

#[derive(Debug, Default)]
pub struct GithubPick<'a> {
    pub release: Option<&'a GithubRelease>,
    pub blocked_by_grace: bool,
}

pub fn pick_github_release(
    releases: &[GithubRelease],
    now: DateTime<Utc>,
    grace_days: u64,
) -> Result<GithubPick<'_>, InvalidVersion> {
    let cutoff = grace_cutoff(now, grace_days);
    let mut had_release = false;
    let mut best = None;
    for release in releases
        .iter()
        .filter(|release| !release.draft && !release.prerelease)
    {
        let Some(published) = release.published_at.as_deref().and_then(parse_time) else {
            continue;
        };
        had_release = true;
        if published <= cutoff && best.is_none_or(|(_, date)| published > date) {
            best = Some((release, published));
        }
    }
    let release = best.map(|(release, _)| release);
    if let Some(invalid) = release.filter(|release| !is_safe_version(&release.tag)) {
        return Err(InvalidVersion(invalid.tag.clone()));
    }
    Ok(GithubPick {
        release,
        blocked_by_grace: had_release && release.is_none(),
    })
}

fn parse_time(time: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(time)
        .ok()
        .map(|time| time.to_utc())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::{server, InstallSource};
    use serde_json::json;

    fn now() -> DateTime<Utc> {
        parse_time("2026-03-20T12:00:00Z").unwrap()
    }

    fn npm(id: &str) -> NpmSpec {
        match server(id).unwrap().source {
            InstallSource::Npm(spec) => spec,
            _ => panic!("expected npm server"),
        }
    }

    #[test]
    fn skips_too_new_and_selects_by_publication_time_at_the_grace_boundary() {
        let response = json!({"time": {
            "created": "2026-03-13T12:00:00Z",
            "modified": "2026-03-13T12:00:00Z",
            "3.0.0": "2026-03-13T12:00:00.001Z",
            "2.0.0": "2026-03-12T12:00:00Z",
            "1.0.0": "2026-03-13T12:00:00Z"
        }});
        assert_eq!(
            pick_npm_version(&response, npm("python"), now(), 7).version,
            Some("1.0.0")
        );
        assert!(pick_npm_version(&response, npm("python"), now(), 9).blocked_by_grace);
        let releases = serde_json::from_value::<Vec<GithubRelease>>(json!([
            {"tag_name":"v3", "published_at":"2026-03-13T12:00:00.001Z"},
            {"tag_name":"v2", "published_at":"2026-03-12T12:00:00Z"},
            {"tag_name":"v1", "published_at":"2026-03-13T12:00:00Z"}
        ]))
        .unwrap();
        assert_eq!(
            pick_github_release(&releases, now(), 7)
                .unwrap()
                .release
                .unwrap()
                .tag,
            "v1"
        );
        assert!(
            pick_github_release(&releases, now(), 9)
                .unwrap()
                .blocked_by_grace
        );
    }

    #[test]
    fn pin_bypasses_grace_and_the_sdk_major_limit() {
        let spec = npm("typescript-sdk");
        let response = json!({"time": {"5.9.3":"2026-03-19T12:00:00Z"}});
        assert!(pick_npm_version(&response, spec, now(), 7).blocked_by_grace);
        let check = VersionCheck::npm(now(), Some("5.9.2"), 7);
        assert_eq!(
            npm_target(spec, Some("6.0.0"), Some(&check), now(), 7),
            Ok(NpmTarget::Pinned("6.0.0"))
        );
        assert_eq!(
            tag_candidates(validate_pin(Some("21.1.0")).unwrap().unwrap()).unwrap()[0],
            "21.1.0"
        );
    }

    #[test]
    fn tag_lookup_tries_both_v_prefix_spellings_in_requested_order() {
        assert_eq!(tag_candidates("v21.1.0").unwrap(), ["v21.1.0", "21.1.0"]);
        assert_eq!(tag_candidates("21.1.0").unwrap(), ["21.1.0", "v21.1.0"]);
        assert_eq!(strip_tag_v("v21.1.0"), Some("21.1.0"));
        assert_eq!(strip_tag_v("21.1.0"), Some("21.1.0"));
        assert!(tag_candidates("..").is_err());
        assert_eq!(tag_candidates("v..").unwrap(), ["v.."]);
    }

    #[test]
    fn github_excludes_prereleases_and_drafts_and_npm_excludes_prereleases() {
        let releases = serde_json::from_value::<Vec<GithubRelease>>(json!([
            {"tag_name":"v3", "published_at":"2026-03-11T12:00:00Z", "draft":true},
            {"tag_name":"v2-rc", "published_at":"2026-03-10T12:00:00Z", "prerelease":true},
            {"tag_name":"v1", "published_at":"2026-03-09T12:00:00Z"}
        ]))
        .unwrap();
        assert_eq!(
            pick_github_release(&releases, now(), 7)
                .unwrap()
                .release
                .unwrap()
                .tag,
            "v1"
        );
        let response = json!({"time": {
            "2.0.0-rc.1":"2026-03-11T12:00:00Z",
            "1.0.0":"2026-03-10T12:00:00Z"
        }});
        assert_eq!(
            pick_npm_version(&response, npm("python"), now(), 7).version,
            Some("1.0.0")
        );
    }

    #[test]
    fn typescript_sdk_tracks_major_five_unless_exactly_pinned() {
        let spec = npm("typescript-sdk");
        let response = json!({"time": {
            "7.0.0":"2026-03-11T12:00:00Z",
            "v5.9.3":"2026-03-10T12:00:00Z",
            "4.9.5":"2026-03-09T12:00:00Z"
        }});
        assert_eq!(
            pick_npm_version(&response, spec, now(), 7).version,
            Some("v5.9.3")
        );
        assert!(
            pick_npm_version(
                &json!({"time":{"7.0.0":"2026-03-11T12:00:00Z"}}),
                spec,
                now(),
                7
            )
            .outside_supported_range
        );
        assert_eq!(
            npm_target(
                spec,
                None,
                Some(&VersionCheck::npm(now(), Some("7.0.0"), 7)),
                now(),
                7
            ),
            Ok(NpmTarget::Probe)
        );
        assert!(!spec.installed_version_allowed("7.0.0", None));
        assert!(!spec.installed_version_allowed("7.0.0", Some("7.0.1")));
        assert!(spec.installed_version_allowed("7.0.0", Some("7.0.0")));
    }

    #[test]
    fn invalid_cached_version_cannot_become_an_npm_target_even_on_probe_failure() {
        let check = VersionCheck::npm(now(), Some("file:../outside"), 7);
        let spec = npm("python");
        assert_eq!(
            npm_target(spec, None, Some(&check), now(), 7),
            Ok(NpmTarget::Probe)
        );
        assert_eq!(check.npm_probe_fallback(spec, 7), None);
        assert_eq!(check.prior_npm_decision(spec), None);
        let response = json!({"time":{"file:../outside":"2026-03-11T12:00:00Z"}});
        assert_eq!(pick_npm_version(&response, spec, now(), 7).version, None);
    }

    #[test]
    fn invalid_pin_fails_only_the_server_using_that_pin_key() {
        let pins = std::collections::HashMap::from([
            ("pyright", "file:../outside"),
            ("yaml-language-server", "1.0.0"),
            ("clangd/clangd", "invalid/tag"),
            ("zigtools/zls", "0.16.0"),
        ]);
        let pin = |id| pins.get(server(id).unwrap().pin_key()).copied();
        assert_eq!(
            npm_target(npm("python"), pin("python"), None, now(), 7),
            Err(InvalidVersion("file:../outside".into()))
        );
        assert_eq!(
            npm_target(npm("yaml"), pin("yaml"), None, now(), 7),
            Ok(NpmTarget::Pinned("1.0.0"))
        );
        assert!(validate_pin(pin("clangd")).is_err());
        assert_eq!(validate_pin(pin("zls")), Ok(Some("0.16.0")));
    }

    #[test]
    fn version_checks_require_matching_grace_for_npm_and_github() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".aft-version-check");
        let npm_check = VersionCheck::npm(now(), Some("1.2.3"), 1);
        npm_check.write(&path).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap(),
            json!({
                "last_checked":"2026-03-20T12:00:00.000Z", "latest_eligible":"1.2.3", "graceDays":1
            })
        );
        assert_eq!(VersionCheck::read(&path), Some(npm_check.clone()));
        let spec = npm("python");
        assert_eq!(
            npm_target(spec, None, Some(&npm_check), now(), 1),
            Ok(NpmTarget::Cached("1.2.3"))
        );
        assert_eq!(
            npm_target(spec, None, Some(&npm_check), now(), 7),
            Ok(NpmTarget::Probe)
        );
        assert_eq!(npm_check.npm_probe_fallback(spec, 7), None);
        assert_eq!(npm_check.prior_npm_decision(spec), Some("1.2.3"));
        assert_eq!(
            npm_target(spec, None, Some(&npm_check), now() + TimeDelta::days(1), 1),
            Ok(NpmTarget::Probe)
        );
        assert_eq!(npm_check.npm_probe_fallback(spec, 1), Some("1.2.3"));

        let github_check = VersionCheck::github(now(), Some("v1.2.3"), 7);
        github_check.write(&path).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap(),
            json!({
                "last_checked":"2026-03-20T12:00:00.000Z", "latest_eligible":"v1.2.3", "graceDays":7
            })
        );
        let from_disk = VersionCheck::read(&path).unwrap();
        assert_eq!(from_disk.github_cached_tag(now(), 7), Some("v1.2.3"));
        assert_eq!(from_disk.github_cached_tag(now(), 14), None);
        assert_eq!(
            from_disk.github_cached_tag(now() - TimeDelta::days(1), 7),
            None
        );
        assert_eq!(
            from_disk.github_cached_tag(now() + TimeDelta::days(7), 7),
            None
        );
        let legacy = VersionCheck {
            grace_days: None,
            ..from_disk
        };
        assert_eq!(legacy.github_cached_tag(now(), 7), None);
        assert_eq!(
            npm_target(spec, None, Some(&legacy), now(), 7),
            Ok(NpmTarget::Probe)
        );
        assert_eq!(legacy.prior_npm_decision(spec), Some("v1.2.3"));
    }
}
