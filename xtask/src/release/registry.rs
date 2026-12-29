//! Anonymous reads of public container packages, with `curl` and no
//! credential of any kind: what a user without a login gets. A registry
//! answers 401, 403 or 404 both for a package that does not exist and for a
//! private one, so the two are reported together as "nothing readable".

use super::error::{Step, Stop};
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

/// Manifest lists only: a version tag of an image is always an index.
const ACCEPT: &str = "Accept: application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json";

pub struct Registry<'a> {
    /// The `curl` executable; a component test substitutes a fake.
    pub curl: &'a Path,
    pub deadline: Duration,
}

struct Response {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.lines().rev().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }
}

/// `ghcr.io/ns/name` → (`ghcr.io`, `ns/name`).
fn split(repository: &str) -> Step<(&str, &str)> {
    repository.split_once('/').ok_or_else(|| {
        Stop::new(
            "manifest-stale",
            format!("{repository} is not a full image repository"),
        )
    })
}

impl Registry<'_> {
    /// `Ok(None)` is a refusal or absence (401, 403, 404).
    /// `what` names the read in errors: preflight redacts a message that
    /// holds the word "token", which the URL of the first request does.
    fn get(&self, what: &str, url: &str, headers: &[String], head: bool) -> Step<Option<Response>> {
        let mut cmd = Command::new(self.curl);
        // `-q` first: no user configuration, so no netrc or stored header.
        cmd.args(["-q", "-sS", "--max-time", "30", "--retry", "2"])
            .args(if head { ["-I"].as_slice() } else { &["-i"] });
        for h in headers {
            cmd.args(["-H", h]);
        }
        cmd.arg(url)
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = super::util::output_bounded(&mut cmd, None, self.deadline).map_err(|e| {
            let code = if e.kind() == std::io::ErrorKind::NotFound {
                "tool-missing"
            } else {
                "network"
            };
            Stop::new(code, format!("curl: {e}"))
        })?;
        if !out.status.success() {
            return Err(Stop::new(
                "network",
                format!("{what}: {}", String::from_utf8_lossy(&out.stderr).trim()),
            ));
        }
        let r = parse(&out.stdout)
            .ok_or_else(|| Stop::new("network", format!("{what}: unreadable response")))?;
        match r.status {
            200 => Ok(Some(r)),
            401 | 403 | 404 => Ok(None),
            other => Err(Stop::new("network", format!("{what}: HTTP {other}"))),
        }
    }

    /// The registry's anonymous pull token; `None` when it refuses one.
    fn token(&self, host: &str, path: &str) -> Step<Option<String>> {
        let url = format!("https://{host}/token?scope=repository:{path}:pull");
        let what = format!("anonymous access to {host}/{path}");
        let Some(r) = self.get(&what, &url, &[], false)? else {
            return Ok(None);
        };
        let v: Value = serde_json::from_slice(&r.body)
            .map_err(|e| Stop::new("network", format!("{what}: {e}")))?;
        match v["token"].as_str().filter(|t| !t.is_empty()) {
            Some(t) => Ok(Some(t.to_string())),
            None => Err(Stop::new("network", format!("{what}: refused"))),
        }
    }

    /// The digest `reference` (a tag or a digest) resolves to.
    pub fn digest(&self, repository: &str, reference: &str) -> Step<Option<String>> {
        let (host, path) = split(repository)?;
        match self.token(host, path)? {
            Some(token) => self.digest_with(host, path, &token, reference),
            None => Ok(None),
        }
    }

    fn digest_with(
        &self,
        host: &str,
        path: &str,
        token: &str,
        reference: &str,
    ) -> Step<Option<String>> {
        let url = format!("https://{host}/v2/{path}/manifests/{reference}");
        let headers = [format!("Authorization: Bearer {token}"), ACCEPT.into()];
        let Some(r) = self.get(&url, &url, &headers, true)? else {
            return Ok(None);
        };
        match r.header("docker-content-digest") {
            Some(d) if d.starts_with("sha256:") => Ok(Some(d.to_string())),
            _ => Err(Stop::new("network", format!("{url}: no content digest"))),
        }
    }

    /// Whether anything in the package can be pulled: its `nightly` tag, or
    /// else any tag that is an image.
    pub fn readable(&self, repository: &str) -> Step<bool> {
        let (host, path) = split(repository)?;
        let Some(token) = self.token(host, path)? else {
            return Ok(false);
        };
        if self.digest_with(host, path, &token, "nightly")?.is_some() {
            return Ok(true);
        }
        let url = format!("https://{host}/v2/{path}/tags/list");
        let Some(r) = self.get(
            &url,
            &url,
            &[format!("Authorization: Bearer {token}")],
            false,
        )?
        else {
            return Ok(false);
        };
        let v: Value = serde_json::from_slice(&r.body)
            .map_err(|e| Stop::new("network", format!("{url}: {e}")))?;
        // Tags named `sha256-…` hold attestations, not images.
        let tag = v["tags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find(|t| !t.starts_with("sha256-"));
        match tag {
            Some(tag) => Ok(self.digest_with(host, path, &token, tag)?.is_some()),
            None => Ok(false),
        }
    }
}

/// The last response in `curl -i` output; a proxy or a retry puts others
/// before it.
fn parse(mut bytes: &[u8]) -> Option<Response> {
    let mut last = None;
    while bytes.starts_with(b"HTTP/") {
        let (at, gap) = [&b"\r\n\r\n"[..], b"\n\n"]
            .iter()
            .filter_map(|gap| {
                let at = bytes.windows(gap.len()).position(|w| w == *gap)?;
                Some((at, gap.len()))
            })
            .min()?;
        let headers = String::from_utf8_lossy(&bytes[..at]).into_owned();
        let status = headers.split_whitespace().nth(1)?.parse().ok()?;
        bytes = &bytes[at + gap..];
        last = Some((status, headers));
    }
    last.map(|(status, headers)| Response {
        status,
        headers,
        body: bytes.to_vec(),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use awman_test_support::TestSandbox;

    const REPO: &str = "ghcr.io/prettysmartdev/awman-codex";

    /// A fake `curl` that logs its arguments and answers by URL.
    fn fake(s: &TestSandbox, cases: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let log = s.root().join("curl.log");
        let script = s.tmp().join("curl.sh");
        let text = format!(
            "#!/bin/sh\necho \"token=${{GH_TOKEN-unset}} $*\" >> '{}'\nfor url in \"$@\"; do :; done\ncase \"$url\" in\n{cases}\n*) printf 'HTTP/2 404\\r\\n\\r\\n' ;;\nesac\n",
            log.display()
        );
        std::fs::write(&script, text).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        s.install_exe(&script, "curl")
    }
    fn registry(curl: &Path) -> Registry<'_> {
        Registry {
            curl,
            deadline: Duration::from_secs(10),
        }
    }
    const TOKEN: &str =
        "*/token*) printf 'HTTP/1.1 200 Connection established\\r\\n\\r\\nHTTP/2 200\\r\\nx: y\\r\\n\\r\\n{\"token\":\"anon\"}' ;;";

    #[test]
    fn a_public_tag_resolves_to_its_digest_without_any_credential() {
        let s = TestSandbox::named("release::registry::public");
        let digest = format!("sha256:{}", "a".repeat(64));
        let curl = fake(
            &s,
            &format!("{TOKEN}\n*/manifests/v1.0.0) printf 'HTTP/2 200\\r\\nDocker-Content-Digest: {digest}\\r\\n\\r\\n' ;;"),
        );
        let r = registry(&curl);
        assert_eq!(r.digest(REPO, "v1.0.0").unwrap(), Some(digest));
        assert_eq!(r.digest(REPO, "v9.9.9").unwrap(), None);
        let log = std::fs::read_to_string(s.root().join("curl.log")).unwrap();
        assert!(log.lines().all(|l| l.starts_with("token=unset -q ")));
        assert!(
            log.contains("https://ghcr.io/token?scope=repository:prettysmartdev/awman-codex:pull")
        );
        assert!(log.contains("Authorization: Bearer anon"));
        assert!(log.contains("application/vnd.oci.image.index.v1+json"));
        s.finish();
    }

    #[test]
    fn missing_and_private_packages_read_alike_and_an_outage_is_not_absence() {
        for (name, cases, expected) in [
            ("private", "*/token*) printf 'HTTP/2 403\\r\\n\\r\\n' ;;".to_string(), Ok(false)),
            ("empty", format!("{TOKEN}\n*/tags/list) printf 'HTTP/2 200\\r\\n\\r\\n{{\"tags\":[\"sha256-ab\"]}}' ;;"), Ok(false)),
            ("other-tag", format!("{TOKEN}\n*/tags/list) printf 'HTTP/2 200\\r\\n\\r\\n{{\"tags\":[\"sha256-ab\",\"v1\"]}}' ;;\n*/manifests/v1) printf 'HTTP/2 200\\ndocker-content-digest: sha256:1\\n\\n' ;;"), Ok(true)),
            ("outage", "*/token*) printf 'HTTP/2 503\\r\\n\\r\\n' ;;".to_string(), Err("network")),
            ("unreachable", "*/token*) echo 'could not resolve host' >&2; exit 6 ;;".to_string(), Err("network")),
        ] {
            let s = TestSandbox::named("release::registry::unreadable");
            let curl = fake(&s, &cases);
            let got = registry(&curl).readable(REPO).map_err(|e| e.code);
            assert_eq!(got, expected.map_err(String::from), "{name}");
            s.finish();
        }
    }
}
