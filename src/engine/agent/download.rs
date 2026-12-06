//! Per-agent Dockerfile download helper.
//!
//! Downloads `Dockerfile.<agent>` from the canonical GitHub raw URL into
//! `<git_root>/.awman/Dockerfile.<agent>`. Falls back to the bundled template
//! at `src/data/templates/Dockerfile.<agent>` when the network is unavailable
//! and a bundled copy is shipped in the binary.

use std::path::Path;

use crate::engine::error::EngineError;
use crate::engine::remote::{HttpClientOptions, HttpCore};

/// GitHub raw URL prefix for awman-shipped Dockerfiles.
pub const DOCKERFILE_RAW_URL_PREFIX: &str =
    "https://raw.githubusercontent.com/prettysmartdev/awman/main/templates";

/// Construct the canonical raw URL for an agent Dockerfile.
pub fn dockerfile_url_for(agent: &str) -> String {
    format!("{DOCKERFILE_RAW_URL_PREFIX}/Dockerfile.{agent}")
}

/// Publish `body` at `dest`, which must lie below `git_root`. The write goes
/// through the Layer 0 [`RepoTree`](crate::data::fs::repo_tree::RepoTree):
/// atomic (sibling file + rename), never through a linked ancestor such as a
/// symlinked `.awman/`, and never through a link at `dest` itself. File
/// I/O: call it on the blocking pool.
pub(crate) fn publish_in_repo(
    git_root: &Path,
    dest: &Path,
    body: &[u8],
) -> Result<(), EngineError> {
    use crate::data::fs::repo_tree::{RepoTree, RepoTreeError};
    let unwritable = |source: RepoTreeError| EngineError::AgentRecipeUnwritable {
        path: dest.to_path_buf(),
        source,
    };
    let tree = RepoTree::open(git_root).map_err(unwritable)?;
    let rel = tree.relative(dest).ok_or_else(|| {
        unwritable(RepoTreeError::Unsafe {
            path: format!(
                "{} (outside the git root {})",
                dest.display(),
                git_root.display()
            ),
        })
    })?;
    tree.write(&rel, body).map_err(unwritable)?;
    Ok(())
}

/// The agent Dockerfile for `agent`, downloaded. On network failure, falls
/// back to the bundled template baked into the binary (when one exists for
/// this agent). Returns `EngineError::AgentDockerfileDownloadFailed` only
/// when no bundled fallback is available. Nothing is written: the caller
/// publishes the bytes ([`publish_in_repo`]) on the blocking pool.
///
/// `project_base_tag` is substituted for `{{AWMAN_BASE_IMAGE}}` in the
/// downloaded (or bundled) Dockerfile content.
pub async fn download_agent_dockerfile(
    agent: &str,
    project_base_tag: &str,
) -> Result<Vec<u8>, EngineError> {
    let url = dockerfile_url_for(agent);
    // One builder for the whole tree (WI 0114 F-28) — the short timeouts and
    // the user agent are this caller's, the client construction is `HttpCore`'s.
    let client_result = HttpCore::client(
        &HttpClientOptions::default()
            .with_timeouts(
                std::time::Duration::from_secs(5),
                std::time::Duration::from_secs(15),
            )
            .with_user_agent("awman"),
    );

    let download_attempt: Result<Vec<u8>, String> = match (
        HttpCore::refuse_public_host_under_test_isolation(&url),
        client_result,
    ) {
        (Err(refused), _) => Err(refused),
        (Ok(()), Err(e)) => Err(format!("client init: {e}")),
        (Ok(()), Ok(client)) => match client.get(&url).send().await {
            Err(e) => Err(format!("GET {url}: {e}")),
            Ok(resp) => {
                if !resp.status().is_success() {
                    Err(format!("HTTP {} when downloading {}", resp.status(), url))
                } else {
                    read_capped(resp, &url).await
                }
            }
        },
    };
    finish_download(agent, project_base_tag, download_attempt)
}

/// The body of `resp`, read in chunks and refused once it exceeds
/// [`MAX_RECIPE_BYTES`](super::image_freshness::MAX_RECIPE_BYTES), the bound
/// every recipe read has. An oversize body is a failed download.
async fn read_capped(mut resp: reqwest::Response, url: &str) -> Result<Vec<u8>, String> {
    let limit = super::image_freshness::MAX_RECIPE_BYTES;
    let too_large = || format!("{url} is larger than {limit} bytes");
    if resp.content_length().is_some_and(|len| len > limit) {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("read body for {url}: {e}"))?
    {
        if (body.len() + chunk.len()) as u64 > limit {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The recipe for `agent` from a download attempt: its body, or on any
/// failure (network, HTTP status, oversize body) the bundled template when
/// one exists, else [`EngineError::AgentDockerfileDownloadFailed`].
fn finish_download(
    agent: &str,
    project_base_tag: &str,
    download_attempt: Result<Vec<u8>, String>,
) -> Result<Vec<u8>, EngineError> {
    let body = match download_attempt {
        Ok(body) => String::from_utf8_lossy(&body).into_owned(),
        // Fall back to the bundled template when one exists.
        Err(network_error) => match crate::data::templates::agent_dockerfile_for(agent) {
            Some(bundled) => bundled.to_string(),
            None => {
                return Err(EngineError::AgentDockerfileDownloadFailed {
                    agent: agent.to_string(),
                    message: network_error,
                })
            }
        },
    };
    Ok(body
        .replace("{{AWMAN_BASE_IMAGE}}", project_base_tag)
        .into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(body: Vec<u8>) -> reqwest::Response {
        reqwest::Response::from(axum::http::Response::new(body))
    }

    /// Round 7 finding 6: a body over the recipe bound is read only up to
    /// the bound and then treated as a failed download: the bundled template
    /// stands in for a first-party agent, any other agent fails.
    #[tokio::test]
    async fn an_oversize_download_falls_back_like_a_network_failure() {
        let limit = super::super::image_freshness::MAX_RECIPE_BYTES as usize;
        let small = read_capped(response(b"FROM {{AWMAN_BASE_IMAGE}}\n".to_vec()), "u")
            .await
            .unwrap();
        assert_eq!(
            finish_download("claude", "base", Ok(small)).unwrap(),
            b"FROM base\n"
        );
        let oversize = read_capped(response(vec![b'#'; limit + 1]), "u").await;
        assert!(oversize.as_ref().unwrap_err().contains("larger than"));
        let bundled = finish_download("claude", "base", oversize.clone()).unwrap();
        assert_eq!(
            bundled,
            crate::data::templates::agent_dockerfile_for("claude")
                .unwrap()
                .replace("{{AWMAN_BASE_IMAGE}}", "base")
                .into_bytes()
        );
        assert!(matches!(
            finish_download("unknown", "base", oversize),
            Err(EngineError::AgentDockerfileDownloadFailed { .. })
        ));
        // Exactly the bound is accepted.
        assert_eq!(
            read_capped(response(vec![b'#'; limit]), "u")
                .await
                .unwrap()
                .len(),
            limit
        );
    }
}
