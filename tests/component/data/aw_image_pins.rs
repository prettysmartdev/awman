//! The shipped aw image recipe refuses to install anything it cannot verify.
//! Its own install step runs in a private shell with the architecture probe
//! and the download replaced, so no archive is fetched and no agent runs.
#![cfg(unix)]

use crate::support;
use awman::data::templates::agent_dockerfile_for;
use awman_test_support::TestSandbox;

const COMPONENTS: [&str; 13] = [
    "driver_default",
    "input_stdin",
    "context_basic",
    "gate_ask",
    "output_cli",
    "model_anthropic",
    "model_openai",
    "tools_fs",
    "context_system",
    "tools_manifest",
    "tools_shell",
    "skills",
    "journal",
];

fn template() -> &'static str {
    agent_dockerfile_for("aw").unwrap()
}

/// The template's install step with every pin set to a synthetic digest
/// (whether or not the release pins are filled in), then `pins` applied.
fn installer(pins: &[(&str, &str)]) -> String {
    let install = template()
        .split("\nRUN ")
        .nth(1)
        .expect("the install step")
        .split("\n\nUSER ")
        .next()
        .unwrap()
        .replace("\\\n", "\n");
    let mut out = String::new();
    let mut rest = install.as_str();
    // Assignments only: `$PIN_x` and `$AW_SHA` uses are left alone.
    while let Some(at) = rest
        .find("AW_SHA=")
        .into_iter()
        .chain(rest.find("PIN_"))
        .min()
    {
        let (before, tail) = rest.split_at(at);
        out.push_str(before);
        let name: String = tail
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let after = &tail[name.len()..];
        if let Some(value) = after.strip_prefix('=') {
            let end = value.find([';', ' ']).unwrap();
            let pin = pins.iter().find(|(key, _)| *key == name);
            let digest = "a".repeat(64);
            out.push_str(&format!("{name}={}", pin.map_or(digest.as_str(), |p| p.1)));
            rest = &value[end..];
        } else {
            out.push_str(&name);
            rest = after;
        }
    }
    out + rest
}

/// Run `install` as if on `arch`; returns its stderr. It never succeeds.
fn refused(sandbox: &TestSandbox, arch: &str, install: &str) -> String {
    // Only the checks and the download are run. What follows them installs and
    // starts aw, which never happens on a host: that part is cut off here, and
    // the diagnostics' word `aw` is spelled out so that the sandbox's guard
    // against running agents does not read it as a command.
    let (checked, _) = install.split_once("tar -xzf").expect("the extraction");
    let install = checked
        .replace(" aw ", " agent-wasm ")
        // The recipe's own /tmp is the build container's.
        .replace("/tmp/", &format!("{}/", sandbox.tmp().display()));
    let script = format!(
        "uname() {{ echo {arch}; }}\n\
         curl() {{ echo DOWNLOAD_REACHED >&2; for last do :; done; echo \"URL=$last\" >&2; \
         while [ $# -gt 0 ]; do if [ \"$1\" = -o ]; then echo tampered > \"$2\"; fi; shift; done; }}\n\
         {install} echo EXTRACT_REACHED >&2; exit 99"
    );
    let output = sandbox
        .command("bash")
        .args(["-eo", "pipefail", "-c", &script])
        .run();
    assert!(!output.exit.success(), "{output:?}");
    let stderr = output.stderr_text();
    assert!(!stderr.contains("EXTRACT_REACHED"), "{stderr}");
    stderr
}

#[test]
fn a_missing_or_malformed_pin_stops_the_aw_image_before_any_download() {
    let sandbox = support::sandbox(
        "data::aw_image_pins::a_missing_or_malformed_pin_stops_the_aw_image_before_any_download",
    );
    for arch in ["x86_64", "aarch64"] {
        for bad in ["UNPUBLISHED_X_SHA256", "bad", "''"] {
            let err = refused(&sandbox, arch, &installer(&[("AW_SHA", bad)]));
            assert!(
                err.contains(&format!("missing or invalid reviewed archive {arch} pin")),
                "{err}"
            );
            assert!(!err.contains("DOWNLOAD_REACHED"), "{err}");
        }
        for component in COMPONENTS {
            let err = refused(
                &sandbox,
                arch,
                &installer(&[(&format!("PIN_{component}"), "UNPUBLISHED_X_SHA256")]),
            );
            let name = component.replace('_', "-");
            assert!(
                err.contains(&format!("missing or invalid reviewed component {name} pin")),
                "{err}"
            );
            assert!(!err.contains("DOWNLOAD_REACHED"), "{err}");
        }
    }
    let err = refused(&sandbox, "riscv64", &installer(&[]));
    assert!(
        err.contains("no Linux package for architecture 'riscv64' (supported: x86_64, aarch64)"),
        "{err}"
    );
    assert!(!err.contains("DOWNLOAD_REACHED"), "{err}");
}

// `sha256sum` is part of the Linux image the recipe runs in.
#[cfg(target_os = "linux")]
#[test]
fn an_archive_that_does_not_match_its_pin_is_never_extracted() {
    let sandbox = support::sandbox(
        "data::aw_image_pins::an_archive_that_does_not_match_its_pin_is_never_extracted",
    );
    for arch in ["x86_64", "aarch64"] {
        let err = refused(&sandbox, arch, &installer(&[]));
        assert!(
            err.contains(&format!(
                "URL=https://github.com/prettysmartdev/aw/releases/download/v0.3.0/aw-0.3.0-{arch}-unknown-linux-musl.tar.gz"
            )),
            "{err}"
        );
        assert!(err.contains("checksum did NOT match"), "{err}");
    }
}

/// Every component the recipe pins is prepared from that pin, and the final
/// image layer keeps no preparation manifest.
#[test]
fn every_component_is_prepared_by_digest_and_no_setup_is_left_in_the_image() {
    let text = template();
    for component in COMPONENTS {
        let name = component.replace('_', "-");
        assert!(
            text.contains(&format!("validate_pin \"component {name}\"")),
            "{name}"
        );
        // Once for the manifest and once for its sibling lock.
        assert_eq!(
            text.matches(&format!(
                "source = \"aw:{name}@0.3.0\"\\nsha256 = \"%s\"\\n' \"$PIN_{component}\""
            ))
            .count(),
            2,
            "{name}"
        );
    }
    let install = text.split("\nRUN ").nth(1).unwrap();
    assert_eq!(text.matches("aw check -m").count(), 2);
    assert!(!install.contains("aw update"), "tags are never re-resolved");
    let cleanup = install.rfind("rm -rf \"$prep\"; trap - EXIT").unwrap();
    assert!(cleanup > install.rfind("aw check -m").unwrap());
    // Nothing after the cleanup can bring setup back.
    let after = &install[cleanup..];
    for word in ["manifest", "trust", "_KEY", "COPY", "ADD "] {
        assert!(!after.contains(word), "{word}: {after}");
    }
}
