//! What must hold for a published image, checked from the host on the
//! exported bytes. The in-image test (`ci/agent-images/checks/verify.sh`) runs
//! with the image's own programs, so an image could answer it as it likes; no
//! program of the image runs here. `build` uses it on what it exported, and
//! `assemble` again on the accepted bytes, right before they are pushed.
use anyhow::{ensure, Context, Result};
use std::{collections::BTreeSet, fs, io::Read, path::Path};

use super::{build::CHECKS_DIR, oci};
use crate::release::util::sha256_file;

/// The rules one image is held against.
pub struct Rules<'a> {
    pub name: &'a str,
    pub is_agent: bool,
    pub labels: &'a [(String, String)],
    pub max_compressed_mib: u64,
    /// Paths that may be setuid or setgid (`setuid-allowed.txt`).
    pub setuid: &'a BTreeSet<String>,
    /// A local build behind a proxy says so through `EXTRA_ARGS_ENV`; the
    /// proxy and CA settings that brings are then not an error.
    pub build_machine_settings: bool,
}

pub fn setuid_allowed(root: &Path) -> Result<BTreeSet<String>> {
    let path = root.join(CHECKS_DIR).join("setuid-allowed.txt");
    Ok(fs::read_to_string(&path)
        .with_context(|| path.display().to_string())?
        .lines()
        .map(|l| l.trim().trim_start_matches('/').to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

/// One plain version number: digits and dots, then an optional suffix.
/// It becomes a label, a log line and part of the release summary.
pub fn agent_version(v: &str) -> Result<()> {
    let core = v
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .map_or(v, |i| &v[..i])
        .trim_end_matches('.');
    let numbers: Vec<&str> = core.split('.').collect();
    ensure!(
        v.len() <= 64
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
            && numbers.len() >= 2
            && numbers.iter().all(|n| !n.is_empty()),
        "{v:?} is not a version number"
    );
    Ok(())
}

/// Settings of the machine that built the image, not of the image.
fn build_machine_variable(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.ends_with("_PROXY")
        || name.contains("CA_BUNDLE")
        || name.contains("CA_CERTS")
        || name.contains("CAINFO")
        || name.contains("CAFILE")
        || name.contains("CAPATH")
        || matches!(
            name.as_str(),
            "SSL_CERT_FILE"
                | "SSL_CERT_DIR"
                | "PIP_CERT"
                | "PIP_INDEX_URL"
                | "PIP_EXTRA_INDEX_URL"
                | "PIP_TRUSTED_HOST"
                | "UV_INDEX_URL"
                | "UV_DEFAULT_INDEX"
                | "NPM_CONFIG_REGISTRY"
                | "NPM_CONFIG_STRICT_SSL"
                | "NODE_TLS_REJECT_UNAUTHORIZED"
                | "GIT_SSL_NO_VERIFY"
        )
}

/// The image configuration: user, folder, entrypoint, environment, labels.
pub fn check_config(p: &oci::Platform, rules: &Rules) -> Result<()> {
    let name = rules.name;
    let config = &p.config["config"];
    let user = config["User"].as_str().unwrap_or("");
    if rules.is_agent {
        ensure!(
            user == "awman",
            "{name}: the image runs as {user:?}, not awman"
        );
    }
    ensure!(
        config["WorkingDir"].as_str() == Some("/workspace"),
        "{name}: working directory is {}",
        config["WorkingDir"]
    );
    ensure!(
        config["Entrypoint"].is_null()
            || config["Entrypoint"]
                .as_array()
                .is_some_and(|e| e.is_empty()),
        "{name}: the image has an entrypoint"
    );
    if !rules.build_machine_settings {
        for env in config["Env"].as_array().into_iter().flatten() {
            let var = env.as_str().and_then(|e| e.split('=').next()).unwrap_or("");
            ensure!(
                !build_machine_variable(var),
                "{name}: the image carries a build machine's {var} setting"
            );
        }
    }
    let got = p.labels();
    for (k, v) in rules.labels {
        ensure!(
            got.get(k) == Some(v),
            "{name}: label {k} is {:?}, expected {v:?}",
            got.get(k)
        );
    }
    for local in ["dev.awman.inputs", "dev.awman.repo"] {
        ensure!(
            !got.contains_key(local),
            "{name}: carries the local-build label {local}"
        );
    }
    ensure!(
        p.compressed_bytes() <= rules.max_compressed_mib * 1024 * 1024,
        "{name}: {} MiB compressed is over the limit of {} MiB",
        p.compressed_bytes() / (1024 * 1024),
        rules.max_compressed_mib
    );
    Ok(())
}

/// Everything about one platform; an error names each finding.
pub fn check(p: &oci::Platform, rules: &Rules) -> Result<()> {
    check_config(p, rules)?;
    let mut found = config_secrets(p)?;
    found.extend(scan_layers(p, rules)?);
    found.sort();
    found.dedup();
    ensure!(
        found.is_empty(),
        "{} ({}): not fit to publish:\n  {}",
        rules.name,
        p.platform,
        found.join("\n  ")
    );
    Ok(())
}

/// Names that hold a credential when they appear below a home folder.
const SECRET_PATHS: &[&str] = &[
    ".credentials.json",
    ".git-credentials",
    ".netrc",
    ".npmrc",
    ".pypirc",
    "auth.json",
    "credentials",
    "hosts.yml",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    ".claude.json",
];
const SECRET_MARKERS: &[&str] = &[
    "-----BEGIN OPENSSH PRIVATE KEY-----",
    "-----BEGIN RSA PRIVATE KEY-----",
    "-----BEGIN EC PRIVATE KEY-----",
    "-----BEGIN DSA PRIVATE KEY-----",
    "-----BEGIN ENCRYPTED PRIVATE KEY-----",
    "-----BEGIN PRIVATE KEY-----",
    "-----BEGIN PGP PRIVATE KEY BLOCK-----",
    "ghp_",
    "gho_",
    "ghs_",
    "ghu_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "sk-ant-",
    "sk-proj-",
    "sk-svcacct-",
    "npm_",
    "hf_",
    "xoxb-",
    "xoxp-",
    "AIza",
    "_authToken=",
    "AKIA",
];

fn token_like(text: &str, marker: &str) -> bool {
    // A marker counts only when a long run of token characters follows it,
    // so prose that mentions a prefix is not a finding.
    if marker.starts_with("-----") {
        // A real key continues on the next line; code that looks for one
        // has a quote or a pattern there.
        return text.match_indices(marker).any(|(i, _)| {
            let body = text[i + marker.len()..].trim_start_matches(['\r', '\n']);
            body.len() < text.len() - i - marker.len()
                && body
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || b"+/=-: ".contains(b))
                    .count()
                    >= 32
        });
    }
    // Prefixes that ordinary identifiers can start with (`npm_config_…`)
    // need a run without separators; the exact lengths are the issuers'.
    let (least, plain) = match marker {
        "npm_" => (36, true),
        "hf_" => (30, true),
        "AKIA" => (16, true),
        "AIza" => (35, false),
        _ => (20, false),
    };
    text.match_indices(marker).any(|(i, _)| {
        if plain && text[..i].ends_with(|c: char| c.is_ascii_alphanumeric()) {
            return false;
        }
        let run = text[i + marker.len()..]
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || (!plain && (*b == b'_' || *b == b'-')))
            .count();
        run >= least
    })
}

/// Where a build or an agent could have left a credential. Debian's own
/// files under `usr/` and the package database are not read.
fn private_place(path: &str) -> bool {
    [
        "home/",
        "root/",
        "workspace/",
        "tmp/",
        "run/",
        "etc/",
        "opt/",
        "srv/",
        "usr/local/",
        "var/tmp/",
        "var/cache/",
        "var/log/",
    ]
    .iter()
    .any(|p| path.starts_with(p))
}

/// Files above this are agent and tool binaries. They hold such prefixes as
/// patterns, so they are not searched; this is a limit of the scan.
const MAX_SCANNED: u64 = 1 << 20;

fn config_secrets(p: &oci::Platform) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let config_text = serde_json::to_string(&p.config)?;
    for marker in SECRET_MARKERS {
        if token_like(&config_text, marker) {
            found.push(format!("image configuration or history contains {marker}…"));
        }
    }
    for env in p.config["config"]["Env"].as_array().into_iter().flatten() {
        let Some((name, value)) = env.as_str().and_then(|e| e.split_once('=')) else {
            continue;
        };
        let upper = name.to_ascii_uppercase();
        let secretish = [
            "TOKEN",
            "SECRET",
            "PASSWORD",
            "API_KEY",
            "APIKEY",
            "CREDENTIAL",
        ]
        .iter()
        .any(|w| upper.contains(w));
        if secretish && !value.is_empty() {
            found.push(format!("environment variable {name} is set in the image"));
        }
    }
    Ok(found)
}

/// A layer path without `./`, `/` or empty parts, with the usrmerge aliases
/// resolved, so that one file has one spelling.
fn normal(path: &str) -> String {
    let path = path
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect::<Vec<_>>()
        .join("/");
    for top in ["bin/", "sbin/", "lib/"] {
        if path.starts_with(top) {
            return format!("usr/{path}");
        }
    }
    path
}

/// Ways to become root that the image must not have.
fn privilege(path: &str, mode: u32, setuid: &BTreeSet<String>) -> Option<String> {
    if mode & 0o6000 != 0 && !setuid.contains(path) {
        return Some(format!("/{path}: unexpected setuid or setgid file"));
    }
    let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
    let in_bin = dir.ends_with("bin");
    if in_bin && matches!(file, "sudo" | "sudoedit" | "doas" | "pkexec") {
        return Some(format!("/{path}: a program that gives root"));
    }
    if path == "etc/sudoers" || path.starts_with("etc/sudoers.d/") || path == "etc/doas.conf" {
        return Some(format!("/{path}: a sudo or doas rule"));
    }
    None
}

/// Accounts: only root has uid 0, and no account can log in with a password.
fn accounts(path: &str, text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let f: Vec<&str> = line.split(':').collect();
        let (name, password) = (f[0], f.get(1).copied().unwrap_or(""));
        if path == "etc/passwd" {
            let uid = f.get(2).and_then(|u| u.parse::<u32>().ok());
            if uid.is_none() || (uid == Some(0)) != (name == "root") {
                found.push(format!("/{path}: account {name:?} has uid {uid:?}"));
            }
            if password != "x" {
                found.push(format!("/{path}: account {name:?} has a password field"));
            }
        } else if !password.starts_with(['!', '*']) {
            found.push(format!("/{path}: account {name:?} can use a password"));
        }
    }
    found
}

fn build_machine_file(path: &str, text: &str) -> bool {
    path.starts_with("usr/local/share/ca-certificates/")
        || ((path.starts_with("etc/apt/apt.conf")
            || matches!(
                path,
                "etc/environment" | "etc/npmrc" | "usr/local/etc/npmrc" | "etc/pip.conf"
            ))
            && text.lines().any(|l| {
                let l = l.trim().to_ascii_lowercase();
                !l.starts_with(['#', '/', ';'])
                    && ["proxy", "cafile", "caroot", "registry", "index-url"]
                        .iter()
                        .any(|w| l.contains(w))
            }))
}

/// Read every layer once: its digest, each entry's header, and the contents
/// of small files in the places above. A file that a later layer removes is
/// still in the image, so every layer counts on its own.
fn scan_layers(p: &oci::Platform, rules: &Rules) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let mut seen_accounts = BTreeSet::new();
    for (digest, _) in &p.layers {
        let file = oci::blob_path(&p.layout, digest)?;
        ensure!(
            format!("sha256:{}", sha256_file(&file)?) == *digest,
            "layer {digest} does not match its digest"
        );
        // A gzip file may have several members. Container runtimes read all of
        // them, so a reader that stops after the first would miss files.
        let mut archive =
            tar::Archive::new(flate2::read::MultiGzDecoder::new(fs::File::open(file)?));
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = normal(&entry.path()?.to_string_lossy());
            let kind = entry.header().entry_type();
            for ext in entry.pax_extensions()?.into_iter().flatten() {
                if ext?.key().unwrap_or("").contains("security.capability") {
                    found.push(format!("/{path}: a file with capabilities"));
                }
            }
            if kind.is_dir() {
                continue;
            }
            if path.split('/').any(|c| c == "..") {
                found.push(format!("/{path}: a path outside the image"));
                continue;
            }
            // The mode of a symlink means nothing; a hard link repeats its
            // target's.
            let mode = if kind.is_symlink() {
                0
            } else {
                entry.header().mode()?
            };
            found.extend(privilege(&path, mode, rules.setuid));
            if matches!(path.as_str(), "etc" | "etc/passwd" | "etc/shadow") && !kind.is_file() {
                found.push(format!("/{path}: not a plain file or folder"));
            }
            if !kind.is_file() || !private_place(&path) {
                continue;
            }
            let name = path.rsplit('/').next().unwrap_or("");
            if SECRET_PATHS.contains(&name) && entry.size() > 0 {
                found.push(format!("/{path}: a file that holds credentials"));
                continue;
            }
            if entry.size() > MAX_SCANNED {
                continue;
            }
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            let text = String::from_utf8_lossy(&bytes);
            if matches!(path.as_str(), "etc/passwd" | "etc/shadow") {
                found.extend(accounts(&path, &text));
                seen_accounts.insert(path.clone());
            }
            if !rules.build_machine_settings && build_machine_file(&path, &text) {
                found.push(format!("/{path}: a build machine's proxy, mirror or CA"));
            }
            for marker in SECRET_MARKERS {
                if token_like(&text, marker) {
                    found.push(format!("/{path}: contains {marker}…"));
                }
            }
        }
    }
    if seen_accounts.len() != 2 {
        found.push("/etc/passwd or /etc/shadow is missing".into());
    }
    Ok(found)
}

/// Small real images for the tests of this module and of `build`.
#[cfg(test)]
pub mod fixture {
    use crate::images::oci;
    use crate::release::util::sha256;
    use serde_json::{json, Value};
    use std::path::Path;

    pub struct File {
        pub path: &'static str,
        pub body: Vec<u8>,
        pub mode: u32,
        pub kind: tar::EntryType,
        pub pax: Vec<(&'static str, Vec<u8>)>,
    }
    pub fn file(path: &'static str, body: &str) -> File {
        File {
            path,
            body: body.as_bytes().to_vec(),
            mode: 0o644,
            kind: tar::EntryType::Regular,
            pax: Vec::new(),
        }
    }
    pub fn accounts() -> Vec<File> {
        vec![
            file(
                "etc/passwd",
                "root:x:0:0:root:/root:/bin/bash\nawman:x:1000:1000::/home/awman:/bin/bash\n",
            ),
            file("etc/shadow", "root:*:1:0:::::\nawman:!:1:0:::::\n"),
        ]
    }
    fn layer(files: &[File]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        for f in files {
            if !f.pax.is_empty() {
                tar.append_pax_extensions(f.pax.iter().map(|(k, v)| (*k, v.as_slice())))
                    .unwrap();
            }
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(f.kind);
            h.set_mode(f.mode);
            if f.kind.is_symlink() || f.kind.is_hard_link() {
                h.set_size(0);
                h.set_link_name("usr/bin/target").unwrap();
                tar.append_data(&mut h, f.path, std::io::empty()).unwrap();
            } else {
                h.set_size(f.body.len() as u64);
                tar.append_data(&mut h, f.path, f.body.as_slice()).unwrap();
            }
        }
        tar.into_inner().unwrap().finish().unwrap()
    }
    /// Write a one-layer layout to `dir` and read it back.
    pub fn layout(dir: &Path, arch: &str, config: Value, files: &[File]) -> oci::Platform {
        std::fs::create_dir_all(dir.join("blobs/sha256")).unwrap();
        let put = |bytes: &[u8]| {
            let digest = format!("sha256:{}", sha256(bytes));
            std::fs::write(oci::blob_path(dir, &digest).unwrap(), bytes).unwrap();
            digest
        };
        let l = layer(files);
        let config =
            serde_json::to_vec(&json!({"os": "linux", "architecture": arch, "config": config}))
                .unwrap();
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2, "mediaType": oci::MANIFEST,
            "config": {"digest": put(&config), "size": config.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                        "digest": put(&l), "size": l.len()}],
        }))
        .unwrap();
        std::fs::write(
            dir.join("index.json"),
            serde_json::to_vec(&json!({"schemaVersion": 2, "manifests": [{
                "mediaType": oci::MANIFEST, "digest": put(&manifest), "size": manifest.len()}]}))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("oci-layout"), br#"{"imageLayoutVersion":"1.0.0"}"#).unwrap();
        oci::read_platform(dir).unwrap()
    }
    pub fn archive(dir: &Path, tar_path: &Path) {
        let mut tar = tar::Builder::new(std::fs::File::create(tar_path).unwrap());
        tar.append_dir_all(".", dir).unwrap();
        tar.finish().unwrap();
    }
    pub fn config(labels: &BTreeLabels) -> Value {
        json!({"User": "awman", "WorkingDir": "/workspace", "Labels": labels, "Env": ["PATH=/usr/bin"]})
    }
    pub type BTreeLabels = std::collections::BTreeMap<String, String>;
}

#[cfg(test)]
mod tests {
    use super::fixture::{accounts as good_accounts, file, layout, File};
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn allowed() -> BTreeSet<String> {
        setuid_allowed(&crate::gates::root()).unwrap()
    }
    fn rules<'a>(setuid: &'a BTreeSet<String>, labels: &'a [(String, String)]) -> Rules<'a> {
        Rules {
            name: "awman-codex",
            is_agent: true,
            labels,
            max_compressed_mib: 1,
            setuid,
            build_machine_settings: false,
        }
    }
    fn verdict(config: serde_json::Value, extra: Vec<File>) -> Result<()> {
        let tmp = tempfile::tempdir().unwrap();
        let mut files = good_accounts();
        files.extend(extra);
        let p = layout(tmp.path(), "amd64", config, &files);
        check(&p, &rules(&allowed(), &[]))
    }
    fn config() -> serde_json::Value {
        fixture::config(&BTreeMap::new())
    }

    #[test]
    fn a_sound_image_passes_and_each_way_to_root_is_refused() {
        let with = |path: &'static str, mode: u32| File {
            mode,
            ..file(path, "x")
        };
        verdict(
            config(),
            vec![
                with("usr/bin/su", 0o4755),
                // The same file by its usrmerge name.
                with("./bin/passwd", 0o4755),
                with("usr/share/bash-completion/completions/sudo", 0o644),
            ],
        )
        .unwrap();
        let capability = File {
            pax: vec![("SCHILY.xattr.security.capability", vec![1, 0, 0, 2])],
            ..file("usr/bin/node", "x")
        };
        let hardlink = File {
            kind: tar::EntryType::Link,
            mode: 0o4755,
            ..file("opt/rootshell", "")
        };
        for (bad, why) in [
            (with("usr/bin/bash", 0o4755), "setuid"),
            (with("opt/codex/helper", 0o2755), "setuid"),
            (hardlink, "setuid"),
            (capability, "capabilities"),
            (with("usr/bin/sudo", 0o755), "gives root"),
            (with("usr/local/bin/doas", 0o755), "gives root"),
            (with("etc/sudoers.d/awman", 0o440), "sudo or doas rule"),
            (
                file(
                    "etc/passwd",
                    "root:x:0:0::/:/bin/sh\nawman:x:0:0::/:/bin/sh\n",
                ),
                "has uid",
            ),
            (
                file("etc/shadow", "awman::1:0:::::\n"),
                "can use a password",
            ),
        ] {
            let path = bad.path;
            let err = format!("{:#}", verdict(config(), vec![bad]).unwrap_err());
            assert!(err.contains(why), "{path}: {err}");
        }
    }

    #[test]
    fn credentials_and_build_machine_files_are_found_outside_the_home_folder() {
        let token = "a1B2".repeat(10);
        for (path, body, why) in [
            ("etc/profile.d/x.sh", format!("T=ghu_{token}"), "ghu_"),
            ("opt/codex/config", format!("sk-proj-{token}"), "sk-proj-"),
            ("usr/local/etc/x", format!("npm_{token}"), "npm_"),
            ("etc/x", format!("_authToken={token}"), "_authToken="),
            (
                "home/awman/key",
                format!("-----BEGIN ENCRYPTED PRIVATE KEY-----\n{token}\n"),
                "ENCRYPTED",
            ),
            ("home/awman/.codex/auth.json", "{}".into(), "credentials"),
            (
                "etc/apt/apt.conf.d/99p",
                "Acquire::http::Proxy \"http://p\";".into(),
                "build machine",
            ),
            (
                "usr/local/share/ca-certificates/x.crt",
                "x".into(),
                "build machine",
            ),
        ] {
            let err = format!(
                "{:#}",
                verdict(config(), vec![file(path, &body)]).unwrap_err()
            );
            assert!(err.contains(why) && err.contains(path), "{path}: {err}");
        }
        // Prose and code that only mention a prefix are not findings.
        verdict(
            config(),
            vec![
                file(
                    "opt/a",
                    "npm_config_registry_and_other_long_names_like_this_one npm_lifecycle_event",
                ),
                file(
                    "opt/b",
                    "if (s.startsWith('-----BEGIN PRIVATE KEY-----')) { /* ghp_ sk-ant- */ }",
                ),
            ],
        )
        .unwrap();
    }

    /// Container runtimes read every member of a gzip layer, so the check must.
    #[test]
    fn a_file_in_a_later_gzip_member_is_found() {
        use std::io::Write;
        let tar = |files: &[(&str, u32, &str)]| {
            let mut tar = tar::Builder::new(Vec::new());
            for (path, mode, body) in files {
                let mut h = tar::Header::new_gnu();
                h.set_mode(*mode);
                h.set_size(body.len() as u64);
                tar.append_data(&mut h, path, body.as_bytes()).unwrap();
            }
            tar.into_inner().unwrap()
        };
        let accounts = good_accounts();
        let text = |i: usize| std::str::from_utf8(&accounts[i].body).unwrap();
        let first = tar(&[
            ("etc/passwd", 0o644, text(0)),
            ("etc/shadow", 0o640, text(1)),
        ]);
        let second = tar(&[("usr/bin/rootshell", 0o4755, "x")]);
        // Without the two zero blocks that end the first archive.
        let gz = |bytes: &[u8]| {
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            gz.write_all(bytes).unwrap();
            gz.finish().unwrap()
        };
        let layer = [gz(&first[..first.len() - 1024]), gz(&second)].concat();

        let tmp = tempfile::tempdir().unwrap();
        let mut p = layout(tmp.path(), "amd64", config(), &accounts);
        let digest = format!("sha256:{}", crate::release::util::sha256(&layer));
        fs::write(oci::blob_path(tmp.path(), &digest).unwrap(), &layer).unwrap();
        p.layers = vec![(digest, layer.len() as u64)];
        let err = check(&p, &rules(&allowed(), &[])).unwrap_err();
        assert!(format!("{err:#}").contains("/usr/bin/rootshell"), "{err:#}");
    }

    #[test]
    fn the_configuration_is_held_against_the_rules() {
        for (patch, why) in [
            (json!({"User": "root"}), "runs as"),
            (json!({"WorkingDir": "/"}), "working directory"),
            (json!({"Entrypoint": ["/x"]}), "entrypoint"),
            (json!({"Entrypoint": "/x"}), "entrypoint"),
            (json!({"Env": ["SSL_CERT_FILE=/x"]}), "SSL_CERT_FILE"),
            (json!({"Env": ["SSL_CERT_DIR=/x"]}), "SSL_CERT_DIR"),
            (json!({"Env": ["GIT_SSL_CAINFO=/x"]}), "GIT_SSL_CAINFO"),
            (
                json!({"Env": ["NODE_EXTRA_CA_CERTS=/x"]}),
                "NODE_EXTRA_CA_CERTS",
            ),
            (json!({"Env": ["https_proxy=http://p"]}), "https_proxy"),
            (json!({"Env": ["OPENAI_API_KEY=x"]}), "OPENAI_API_KEY"),
            (json!({"Labels": {"dev.awman.repo": "x"}}), "local-build"),
        ] {
            let mut c = config();
            for (k, v) in patch.as_object().unwrap() {
                c[k] = v.clone();
            }
            let err = format!("{:#}", verdict(c, vec![]).unwrap_err());
            assert!(err.contains(why), "{patch}: {err}");
        }
        let tmp = tempfile::tempdir().unwrap();
        let p = layout(tmp.path(), "amd64", config(), &good_accounts());
        let labels = [("awman.agent".to_string(), "codex".to_string())];
        let err = check(&p, &rules(&allowed(), &labels)).unwrap_err();
        assert!(format!("{err:#}").contains("label awman.agent"));
    }

    #[test]
    fn an_agent_version_is_one_plain_version_number() {
        for ok in ["0.180.0", "2.1.358", "1.2", "1.2.3-beta.1", "1.2.3+build-7"] {
            agent_version(ok).unwrap();
        }
        for bad in [
            "",
            "1",
            "v1.2",
            "1..2",
            ".1.2",
            "1.2.3\n::set-output name=x::y",
            "1.2 3",
            "1.2.3`x`",
            &format!("1.{}", "2".repeat(80)),
        ] {
            assert!(agent_version(bad).is_err(), "{bad:?}");
        }
    }
}
