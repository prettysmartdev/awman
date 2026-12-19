//! The phase driver (design 3.1, 3.5, 7.4, 7.5). One entry point starts or
//! resumes a release:
//!
//! 1. resolve the repository and this clone's owner ID;
//! 2. recover identity from the remote claim and the private journal
//!    (HEAD never overrides a pinned R);
//! 3. admit a new attempt, or check only the prerequisites of unfinished
//!    phases on resume;
//! 4. run the first incomplete phase onwards, re-probing completed phases
//!    whose external state could have changed.
//!
//! The same code runs against GitHub and the fault-injection world.

use super::error::{Kind, Step, Stop};
use super::evidence::{ClaimDoc, Owner};
use super::forge::{RefWrite, RepoInfo};
use super::journal::{
    operation_key, Journal, PhaseRecord, StateRoot, Status, Store, PHASES, SCHEMA,
};
use super::plan::Plan;
use super::preflight;
use super::progress::Progress;
use super::timing::{lifecycle, Data, EventId, EventInput, Outcome, Recorder, SpanId};
use super::util::{random_id, sha256_file, valid_ssh_destination, valid_version};
use super::world::World;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub version: Option<String>,
    pub linux_host: Option<String>,
    pub rehearse: bool,
    pub supersede: bool,
    pub takeover: Option<String>,
    /// The only repository a production release may run against; `None`
    /// accepts the forge's repository (fault world).
    pub canonical_repo: Option<String>,
    /// When release preparation began (`DECIDED_AT`), for the hour target.
    pub decided_at: Option<awman_time::DateTime<awman_time::Utc>>,
    pub decided_at_raw: Option<String>,
    /// `REHEARSAL_REPO`: complete publication rehearsal in a disposable,
    /// allowlisted repository under the `rehearsal-*` tag namespace.
    pub rehearsal_repo: Option<String>,
}

pub struct Ctx<'a> {
    pub w: &'a World,
    pub store: Store,
    pub j: Journal,
    pub plan: Plan,
    pub repo: RepoInfo,
    pub linux_host: Option<String>,
    pub previous_owners: Vec<Owner>,
    /// Native errors held back so hosted work keeps going (design 3.4).
    pub deferred: Vec<Stop>,
    /// Items automatically retried during this invocation (once each).
    pub retried: BTreeSet<String>,
    pub controller_sha256: String,
    /// Native hosts created for this invocation (they own started children).
    pub hosts: BTreeMap<String, Box<dyn super::native::NativeHost + 'a>>,
    /// Monotonic start of this invocation (bootstrap included).
    pub invoked: std::time::Instant,
    pub(crate) sbx_workers:
        BTreeMap<String, std::thread::JoinHandle<Step<super::runtime_smoke::sbx::SbxSmokeRecord>>>,
    pub progress: Option<Progress>,
    pub fresh: bool,
}

impl Ctx<'_> {
    pub fn save(&self) -> Step {
        self.store.save(&self.j)
    }

    pub fn plan_path(&self) -> PathBuf {
        self.store.path("plan.json")
    }

    /// A read-only detached checkout of R inside the private state.
    pub fn source_dir(&self) -> Step<PathBuf> {
        self.w
            .source
            .checkout(&self.j.commit, &self.store.path("src"))
    }

    pub fn claim_key(&self) -> String {
        claim_key(&self.j.version, self.j.mode(), &self.j.owner)
    }

    /// Fast-forward the remote claim to the journal's durable records.
    pub fn update_claim(&mut self, seal: Option<&[u8]>) -> Step {
        let doc = ClaimDoc::from_journal(&self.j, self.previous_owners.clone());
        let mut files = BTreeMap::from([
            (
                "claim.json".to_string(),
                serde_json::to_vec_pretty(&doc).map_err(anyhow::Error::from)?,
            ),
            (
                "plan.json".to_string(),
                std::fs::read(self.plan_path()).map_err(anyhow::Error::from)?,
            ),
        ]);
        if let Some(seal) = seal {
            files.insert("seal.json".into(), seal.to_vec());
        } else if self.j.release.seal_sha256.is_some() {
            files.insert(
                "seal.json".into(),
                std::fs::read(self.store.path("evidence/seal.json"))
                    .map_err(anyhow::Error::from)?,
            );
        }
        let key = self.claim_key();
        let parent = self.j.claim_oid.clone();
        match self.w.forge.write_claim(
            &key,
            parent.as_deref(),
            &files,
            &format!("awman release {} claim", self.j.version),
        )? {
            RefWrite::Done(oid) => {
                self.j.claim_oid = Some(oid);
                self.save()
            }
            RefWrite::Rejected(current) => Err(Stop::new(
                "state-foreign",
                format!(
                    "the claim for {} moved to {} while this attempt held it",
                    self.j.version,
                    current.as_deref().unwrap_or("nothing")
                ),
            )),
        }
    }

    /// Compatibility diagnostic (`legacy.compat`); never a required boundary.
    pub fn timing(&self, phase: &str, event: &str, detail: &str) {
        self.store.timing(self.w.clock.now(), phase, event, detail);
    }

    /// Record one typed timing event (an instant, a reuse, or an imported
    /// source edge with an explicit stamp).
    pub fn timing_event(&self, input: EventInput) -> Option<EventId> {
        self.store.timing_event(self.w.clock.now(), input)
    }

    /// Begin an interval; `None` only when no recorder is attached. Always
    /// run the operation regardless, and pass the result to `timing_end`.
    pub fn timing_begin(&self, input: EventInput) -> Option<SpanId> {
        match self.store.timing_recorder() {
            Some(r) => Some(r.begin(self.w.clock.now(), input)),
            None => {
                self.store.note_unrecorded();
                None
            }
        }
    }

    /// End an interval begun by `timing_begin` (controller stamp). A missing
    /// span latches the gap; it never creates an apparently complete interval.
    pub fn timing_end(&self, span: Option<&str>, outcome: Outcome, data: Data) {
        self.timing_end_with(span, outcome, None, data);
    }

    /// `timing_end` with a stable reason/stop code on the end edge.
    pub fn timing_end_with(
        &self,
        span: Option<&str>,
        outcome: Outcome,
        reason_code: Option<&str>,
        data: Data,
    ) {
        match (self.store.timing_recorder(), span) {
            (Some(r), Some(span)) => {
                r.end_with_reason(self.w.clock.now(), span, outcome, reason_code, data)
            }
            (Some(r), None) => r.end(self.w.clock.now(), "", outcome, data),
            (None, _) => self.store.note_unrecorded(),
        }
    }

    pub fn timing_recorder(&self) -> Option<Recorder> {
        self.store.timing_recorder()
    }

    pub fn progress(&self, key: &str, detail: String) {
        if let Some(progress) = &self.progress {
            progress.update(key, detail);
        }
    }

    pub fn event(&self, detail: &str) {
        if let Some(progress) = &self.progress {
            progress.event(detail);
        }
    }
}

pub fn claim_key(version: &str, mode: &str, owner: &str) -> String {
    match mode {
        "rehearsal" => format!("rehearsal-{version}-{}", &owner[..8]),
        "disposable" => format!("disposable-{version}"),
        _ => version.to_string(),
    }
}

pub fn state_dir_name(version: &str, mode: &str) -> String {
    match mode {
        "rehearsal" => format!("rehearsal-{version}"),
        "disposable" => format!("disposable-{version}"),
        _ => version.to_string(),
    }
}

impl Options {
    pub fn mode(&self) -> &'static str {
        if self.rehearse {
            "rehearsal"
        } else if self.rehearsal_repo.is_some() {
            "disposable"
        } else {
            "production"
        }
    }
}

/// `REHEARSAL_REPO` boundary (design 7.13): only an explicitly allowlisted
/// disposable repository, never the canonical one, and the clone must point
/// at it. The allowlist is this clone's local git config
/// `awman.release.rehearsalRepos` (comma-separated), set by the maintainer
/// as the explicit authorization of remote writes there.
pub fn check_disposable(disposable: &str, actual: &str, allowlist: Option<&str>) -> Step {
    if disposable.eq_ignore_ascii_case(super::CANONICAL_REPO) {
        return Err(Stop::new(
            "rehearsal-refused",
            format!("{disposable} is the production repository; REHEARSAL_REPO must be a disposable repository"),
        ));
    }
    if !actual.eq_ignore_ascii_case(disposable) {
        return Err(Stop::new(
            "wrong-repo",
            format!("origin is {actual}, but REHEARSAL_REPO is {disposable}"),
        ));
    }
    let listed = allowlist
        .unwrap_or_default()
        .split(',')
        .any(|r| r.trim().eq_ignore_ascii_case(disposable));
    if !listed {
        return Err(Stop::new(
            "rehearsal-refused",
            format!("{disposable} is not in git config awman.release.rehearsalRepos"),
        )
        .with_remedy(format!(
            "authorize it explicitly: git config --local awman.release.rehearsalRepos {disposable}"
        )));
    }
    Ok(())
}

fn parse_claim(c: &super::forge::Claim) -> Step<ClaimDoc> {
    let bytes = c.files.get("claim.json").ok_or_else(|| {
        Stop::new(
            "state-foreign",
            format!("claim {} has no claim.json", c.oid),
        )
    })?;
    let doc: ClaimDoc = serde_json::from_slice(bytes).map_err(|e| {
        Stop::new(
            "state-foreign",
            format!("claim {} is not a release claim: {e}", c.oid),
        )
    })?;
    if let Some(raw) = &doc.decided_at_raw {
        let parsed = awman_time::DateTime::parse_from_rfc3339(raw)
            .map_err(|_| Stop::new("state-foreign", "claim has an invalid decision timestamp"))?
            .with_timezone(&awman_time::Utc);
        if doc.decided_at != Some(parsed) {
            return Err(Stop::new(
                "state-foreign",
                "claim decision timestamp contradicts its raw identity",
            ));
        }
    }
    Ok(doc)
}

fn check_linux_destination(frozen: Option<&str>, current: Option<&str>) -> Step {
    if frozen == current {
        Ok(())
    } else {
        Err(Stop::new(
            "linux-host-changed",
            "the KVM/Docker SSH destination differs from the frozen attempt",
        ))
    }
}

/// A journal rebuilt from the remote claim after the private state was lost:
/// identity, plan and run IDs survive; local bytes are re-downloaded by
/// pinned artifact ID, and a sealed attempt keeps its seal.
fn rebuild(
    w: &World,
    claim: &super::forge::Claim,
    doc: &ClaimDoc,
    store: &Store,
    repo: &RepoInfo,
    now: awman_time::DateTime<awman_time::Utc>,
) -> Step<Journal> {
    let plan = claim
        .files
        .get("plan.json")
        .ok_or_else(|| Stop::new("state-foreign", "claim has no plan.json"))?;
    super::util::write_atomic(&store.path("plan.json"), plan)?;
    let (p, _) = Plan::parse(plan)?;
    let mut j = Journal {
        schema: SCHEMA,
        version: doc.version.clone(),
        repo: repo.full_name.clone(),
        repository_id: doc.repository_id,
        rehearsal: doc.mode == "rehearsal",
        disposable_repo: (doc.mode == "disposable").then(|| repo.full_name.clone()),
        nonce: doc.nonce.clone(),
        commit: doc.commit.clone(),
        tree: doc.tree.clone(),
        base_main: doc.base_main.clone(),
        push_ref: doc.push_ref.clone(),
        generation: doc.generation,
        operation: doc.operation.clone(),
        owner: doc.owner.id.clone(),
        plan_sha256: doc.plan_sha256.clone(),
        policy_sha256: doc.policy_sha256.clone(),
        manifest_sha256: p.manifest_sha256.clone(),
        // The original admission time keeps the timing identity (design
        // 7.12); a claim from before it was recorded falls back to now.
        started: doc.started.unwrap_or(now),
        decided_at: doc.decided_at,
        invocations: Vec::new(),
        claim_oid: Some(claim.oid.clone()),
        phases: BTreeMap::new(),
        ci: Default::default(),
        builds: BTreeMap::new(),
        native: BTreeMap::new(),
        sbx_selection: None,
        linux_host: doc.linux_host.clone(),
        sbx_smoke: BTreeMap::new(),
        release: Default::default(),
        timing: None,
        native_stage: BTreeMap::new(),
        decided_at_raw: doc.decided_at_raw.clone(),
        preflight: None,
    };
    j.sbx_selection = doc.sbx_selection.clone();
    let done = |j: &mut Journal, phase: &str| {
        j.phases.insert(
            phase.into(),
            PhaseRecord {
                status: Status::Done,
                ..Default::default()
            },
        );
    };
    done(&mut j, "pin");
    if let Some(run) = doc.ci_run {
        j.ci.dispatch = super::journal::Dispatch {
            key: j.key("ci"),
            acked: true,
            run_id: Some(run),
            ..Default::default()
        };
    }
    for (asset, run) in &doc.build_runs {
        let b = j.builds.entry(asset.clone()).or_default();
        b.dispatch = super::journal::Dispatch {
            key: format!("build-{}-{asset}", &doc.operation[..12]),
            acked: true,
            run_id: Some(*run),
            ..Default::default()
        };
    }
    if let (Some(seal_sha), Some(seal)) = (&doc.seal_sha256, claim.files.get("seal.json")) {
        if super::util::sha256(seal) != *seal_sha {
            return Err(Stop::new(
                "seal-mismatch",
                "the claim's seal.json does not match its recorded digest",
            ));
        }
        super::util::write_atomic(&store.path("evidence/seal.json"), seal)?;
        j.release.seal_sha256 = Some(seal_sha.clone());
        j.release.draft_id = doc.draft_id;
        restore_sealed_evidence(w, store, &p, seal, &mut j)?;
        for p in ["push", "dispatch", "collect", "native", "seal"] {
            done(&mut j, p);
        }
    }
    store.log(
        "preflight",
        &format!("journal rebuilt from claim {}", claim.oid),
    );
    Ok(j)
}

/// A sealed attempt whose journal was lost recovers its validation records
/// from the sealed `release-evidence.json` on the draft (authenticated by
/// the seal's digest), never from the reconstruction time: evidence ages,
/// CI/build/native records and the native map are what the seal froze. A
/// record without a completion time keeps no age, and `expiry` then blocks.
fn restore_sealed_evidence(
    w: &World,
    store: &Store,
    plan: &Plan,
    seal_bytes: &[u8],
    j: &mut Journal,
) -> Step {
    let seal: super::evidence::Seal = serde_json::from_slice(seal_bytes)
        .map_err(|e| Stop::new("seal-mismatch", format!("seal.json: {e}")))?;
    let sealed = seal
        .assets
        .iter()
        .find(|a| a.name == plan.evidence)
        .ok_or_else(|| Stop::new("seal-mismatch", format!("the seal lacks {}", plan.evidence)))?;
    let dest = store.path(&format!("evidence/{}", plan.evidence));
    w.forge.download_asset(sealed.asset_id, &dest)?;
    if sha256_file(&dest).ok().as_deref() != Some(sealed.sha256.as_str()) {
        return Err(Stop::new(
            "seal-mismatch",
            format!(
                "draft asset {} differs from the sealed {}",
                sealed.asset_id, plan.evidence
            ),
        ));
    }
    let ev: serde_json::Value = super::util::read_json(&dest)
        .map_err(|e| Stop::new("seal-mismatch", format!("{}: {e:#}", plan.evidence)))?;
    if ev["commit"] != j.commit.as_str() || ev["plan_sha256"] != j.plan_sha256.as_str() {
        return Err(Stop::new(
            "seal-mismatch",
            format!("sealed {} names another commit or plan", plan.evidence),
        ));
    }
    let time = |v: &serde_json::Value| serde_json::from_value(v.clone()).ok();
    j.ci.run_attempt = ev["ci"]["run_attempt"].as_u64().unwrap_or(0) as u32;
    j.ci.reused = ev["ci"]["reused"] == true;
    j.ci.verified_sha256 = ev["ci"]["verified_sha256"].as_str().map(str::to_string);
    j.ci.completed = time(&ev["ci"]["completed"]);
    for a in ev["assets"].as_array().cloned().unwrap_or_default() {
        let name = a["name"].as_str().unwrap_or_default().to_string();
        let b = j.builds.entry(name).or_default();
        b.sha256 = a["sha256"].as_str().map(str::to_string);
        b.size = a["size"].as_u64().unwrap_or(0);
        b.run_attempt = a["build"]["run_attempt"].as_u64().unwrap_or(0) as u32;
        b.artifact_id = a["build"]["artifact_id"].as_u64();
        b.build_json_sha256 = a["build"]["build_json_sha256"].as_str().map(str::to_string);
        b.attestation = serde_json::from_value(a["attestation"].clone()).ok();
        b.kit = serde_json::from_value(a["kit"].clone()).ok();
        b.additional_kits =
            serde_json::from_value(a["additional_kits"].clone()).unwrap_or_default();
        b.validated = time(&a["validated"]);
    }
    j.native = serde_json::from_value(ev["native"].clone()).unwrap_or_default();
    let selection =
        serde_json::from_value(ev["sbx_selection"].clone()).map_err(anyhow::Error::from)?;
    if j.sbx_selection != selection || j.linux_host.as_deref() != ev["linux_host"].as_str() {
        return Err(Stop::new(
            "seal-mismatch",
            "sealed SBX selection differs from claim",
        ));
    }
    j.sbx_smoke = serde_json::from_value(ev["sbx_smoke"].clone()).map_err(anyhow::Error::from)?;
    Ok(())
}

/// Start or resume. `Ok(())` means verified publication (or, for a
/// rehearsal, a complete prepublication rehearsal).
pub fn run(w: &World, root: &StateRoot, opts: &Options) -> Step {
    let invoked = std::time::Instant::now();
    // The whole invocation is measured, including refused admission and
    // resume checks (design 2.1); `doctor` is not a release attempt.
    let timing = lifecycle::open_invocation(w, root, opts.mode(), w.clock.now(), invoked);
    if let Some(t) = &timing {
        println!(
            "release: resolving repository; invocation timings: {}",
            root.root
                .join("timing-invocations")
                .join(t.recorder.identity().invocation_id)
                .join("timings.jsonl")
                .display()
        );
    }
    let result = (|| {
        if let Some(version) = &opts.version {
            if !valid_version(version) {
                return Err(Stop::new("usage", "VERSION must be vX.Y.Z"));
            }
            let store = Store::view(&root.version_dir(&state_dir_name(version, opts.mode())));
            let j = store.load()?;
            let journal_raw = j.as_ref().and_then(|j| {
                j.decided_at_raw
                    .clone()
                    .or_else(|| j.decided_at.map(|d| d.to_rfc3339()))
            });
            let raw = opts
                .decided_at_raw
                .clone()
                .or_else(|| opts.decided_at.map(|d| d.to_rfc3339()));
            let decision = super::timing::decision::resolve(
                &root.root,
                version,
                opts.mode(),
                raw.as_deref(),
                journal_raw.as_deref(),
                w.clock.now(),
            )?;
            lifecycle::close_preparation(&root.root, decision.as_ref(), w.clock.now())?;
        }
        run_invocation(w, root, opts, invoked, timing.as_ref())
    })()
    .map_err(|stop| exact_recovery(w, root, opts, stop));
    if let Some(t) = &timing {
        lifecycle::close_invocation(w, t, &result);
    }
    result
}

fn run_invocation(
    w: &World,
    root: &StateRoot,
    opts: &Options,
    invoked: std::time::Instant,
    timing: Option<&lifecycle::Invocation>,
) -> Step {
    let repo = w.forge.repo()?;
    if let Some(canonical) = &opts.canonical_repo {
        if &repo.full_name != canonical {
            return Err(Stop::new(
                "wrong-repo",
                format!(
                    "origin is {}, releases come from {canonical}",
                    repo.full_name
                ),
            ));
        }
    }
    let origin = w.source.origin_repo()?;
    if origin != repo.full_name {
        return Err(Stop::new(
            "wrong-repo",
            format!("origin {origin} differs from {}", repo.full_name),
        ));
    }
    if let Some(disposable) = &opts.rehearsal_repo {
        if opts.rehearse {
            return Err(Stop::new(
                "usage",
                "REHEARSE=1 and REHEARSAL_REPO are separate modes; choose one",
            ));
        }
        check_disposable(
            disposable,
            &repo.full_name,
            w.source
                .config_get("awman.release.rehearsalRepos")
                .as_deref(),
        )?;
    }
    if !repo.can_push {
        return Err(Stop::new(
            "gh-auth",
            format!("this gh login cannot push to {}", repo.full_name),
        ));
    }
    let owner = root.owner_id()?;
    let head = w.source.head()?;
    let version = match &opts.version {
        Some(v) => v.clone(),
        None => preflight::version_at(w, &head.commit)?,
    };
    if !valid_version(&version) {
        return Err(Stop::new(
            "usage",
            format!("`{version}` is not a vX.Y.Z version"),
        ));
    }
    let linux_host = opts
        .linux_host
        .clone()
        .or_else(|| w.source.config_get("awman.release.linuxHost"));
    if let Some(h) = &linux_host {
        if !valid_ssh_destination(h) {
            return Err(Stop::new(
                "usage",
                format!("LINUX_HOST `{h}` is not a plain user@host destination"),
            ));
        }
    }
    let dir = root.version_dir(&state_dir_name(&version, opts.mode()));
    let store = Store::open(&dir)?;
    store.log("preflight", "resolving admission identity");
    let ledger = timing.map(|t| {
        root.root
            .join("timing-invocations")
            .join(t.recorder.identity().invocation_id)
            .join("timings.jsonl")
    });
    let bootstrap = Progress::start(
        "admission",
        &version,
        &head.commit,
        &store.path("logs/preflight.log").display().to_string(),
        &ledger.map(|p| p.display().to_string()).unwrap_or_default(),
        false,
    );
    let mut journal = store.load()?;
    // A SUPERSEDE whose new selection was not admitted yet: the old attempt
    // is archived and must not be rebuilt from its (still current) claim.
    let superseding = match &journal {
        Some(_) if !opts.supersede => {
            // The operator resumed the old attempt instead; forget the marker.
            let _ = std::fs::remove_file(store.path(SUPERSEDING));
            None
        }
        Some(_) => None,
        None => load_superseding(&store)?,
    };
    let key = claim_key(&version, opts.mode(), &owner);
    let mut claim = w.forge.read_claim(&key)?;
    bootstrap.end("finished");
    let mut previous_owners = Vec::new();
    let mut took_over = false;

    // ── identity recovery ────────────────────────────────────────────────
    if let Some(c) = &claim {
        let mut doc = parse_claim(c)?;
        let claim_raw = doc
            .decided_at_raw
            .clone()
            .or_else(|| doc.decided_at.map(|d| d.to_rfc3339()));
        let flag_raw = opts
            .decided_at_raw
            .clone()
            .or_else(|| opts.decided_at.map(|d| d.to_rfc3339()));
        super::timing::decision::resolve(
            &root.root,
            &version,
            opts.mode(),
            flag_raw.as_deref(),
            claim_raw.as_deref(),
            w.clock.now(),
        )?;
        if doc.owner.id != owner {
            if opts.takeover.as_deref() == Some(doc.owner.id.as_str()) {
                doc.previous_owners.push(doc.owner.clone());
                took_over = true;
                store.log(
                    "preflight",
                    &format!("explicit takeover from {}", doc.owner.id),
                );
            } else {
                return Err(Stop::new(
                    "attempt-locked",
                    format!(
                        "{version} is owned by {} on {} (pid {})",
                        doc.owner.id, doc.owner.host, doc.owner.pid
                    ),
                )
                .with_remedy(format!(
                    "resume from that clone; or stop it and run make release TAKEOVER={}",
                    doc.owner.id
                )));
            }
        }
        previous_owners = doc.previous_owners.clone();
        match &journal {
            Some(j)
                if j.commit != doc.commit
                    || j.generation != doc.generation
                    || j.sbx_selection != doc.sbx_selection
                    || j.linux_host != doc.linux_host =>
            {
                return Err(Stop::new(
                    "state-foreign",
                    format!(
                        "the claim pins {} generation {}, local state pins {} generation {}",
                        &doc.commit[..12],
                        doc.generation,
                        &j.commit[..12],
                        j.generation
                    ),
                ));
            }
            Some(_) => {}
            None if superseding.is_some() => {
                let m = superseding.as_ref().expect("checked");
                if doc.generation != m.generation || doc.commit != m.commit {
                    return Err(Stop::new(
                        "state-foreign",
                        format!(
                            "the claim pins {} generation {}, the interrupted supersede archived {} generation {}",
                            &doc.commit[..12],
                            doc.generation,
                            &m.commit[..12.min(m.commit.len())],
                            m.generation
                        ),
                    ));
                }
            }
            None => {
                let mut j = rebuild(w, c, &doc, &store, &repo, w.clock.now())?;
                j.owner = owner.clone();
                store.save(&j)?;
                journal = Some(j);
            }
        }
        if let Some(j) = journal.as_mut() {
            j.owner = owner.clone();
            j.claim_oid = Some(c.oid.clone());
        }
    } else if let Some(j) = &journal {
        if j.claim_oid.is_some() {
            return Err(Stop::new(
                "state-foreign",
                format!("the remote claim for {version} disappeared; another operator may have abandoned it"),
            )
            .with_remedy(format!("inspect the release, then make release-abandon VERSION={version} to start over")));
        }
    }

    let journal_raw = journal.as_ref().and_then(|j| {
        j.decided_at_raw
            .clone()
            .or_else(|| j.decided_at.map(|d| d.to_rfc3339()))
    });
    let flag_raw = opts
        .decided_at_raw
        .clone()
        .or_else(|| opts.decided_at.map(|d| d.to_rfc3339()));
    let decision = super::timing::decision::resolve(
        &root.root,
        &version,
        opts.mode(),
        flag_raw.as_deref(),
        journal_raw.as_deref(),
        w.clock.now(),
    )?;
    let mut resolved = opts.clone();
    if let Some(d) = &decision {
        resolved.decided_at = Some(d.decided_at);
        resolved.decided_at_raw = Some(d.decided_at_raw.clone());
        lifecycle::close_preparation(&root.root, Some(d), w.clock.now())?;
        if let Some(j) = journal.as_mut() {
            j.decided_at = Some(d.decided_at);
            j.decided_at_raw = Some(d.decided_at_raw.clone());
        }
    }
    let opts = &resolved;

    // ── timing identity (WI 0097 design 1.1) ────────────────────────────
    // Attach this invocation's provisional ledger to the attempt ledger: a
    // resumed attempt keeps its lineage, attempt and frozen context; a
    // journal without timing identity (older, or rebuilt from the claim)
    // recovers it from the surviving ledger or records the history loss.
    let rec = timing.map(|t| t.recorder.clone());
    if let Some(r) = &rec {
        let kind = r.identity().context.kind;
        let now = w.clock.now();
        match journal.as_mut() {
            Some(j) => {
                let (meta, lost) = match j.timing.clone() {
                    Some(m) => (m, false),
                    None => match lifecycle::recover_meta(&store, &j.operation) {
                        Some(m) => (m, false),
                        None => {
                            let mut m = lifecycle::new_meta(kind, None)?;
                            m.context.selection = lifecycle::selection_of(j);
                            (m, true)
                        }
                    },
                };
                let binding = lifecycle::binding_of(j, None);
                let identity = lifecycle::identity_of(&meta, &r.identity().invocation_id, binding);
                r.attach(&store.timing_path(), identity, now);
                if lost {
                    r.record(
                        now,
                        EventInput::instant("preflight", "ledger.history-lost")
                            .with_reason(super::timing::reason::LEDGER_HISTORY_LOST)
                            .datum("reason", "attempt state has no timing identity"),
                    );
                    if let Some(d) = j.decided_at {
                        r.record(now, lifecycle::decision(d));
                    }
                }
                j.timing = Some(meta);
            }
            None => {
                let previous = superseding.as_ref().and_then(|m| m.timing.as_ref());
                let meta_path = store.path("admission-meta.json");
                let meta = if meta_path.exists() {
                    let saved: super::journal::TimingMeta = super::util::read_json(&meta_path)
                        .map_err(|e| {
                            Stop::new("state-corrupt", format!("admission timing identity: {e:#}"))
                        })?;
                    if saved.context.kind != kind
                        || decision
                            .as_ref()
                            .is_some_and(|d| d.sample_id != saved.sample_id)
                    {
                        return Err(Stop::new(
                            "state-corrupt",
                            "admission timing identity contradicts decision/mode",
                        ));
                    }
                    if saved.supersedes_attempt_id.as_deref()
                        == previous.map(|p| p.attempt_id.as_str())
                    {
                        saved
                    } else {
                        lifecycle::new_meta_for_decision(
                            kind,
                            previous,
                            decision.as_ref().map(|d| d.sample_id.as_str()),
                        )?
                    }
                } else {
                    lifecycle::new_meta_for_decision(
                        kind,
                        previous,
                        decision.as_ref().map(|d| d.sample_id.as_str()),
                    )?
                };
                super::util::write_json(&meta_path, &meta)?;
                let identity =
                    lifecycle::identity_of(&meta, &r.identity().invocation_id, Default::default());
                r.attach(&store.timing_path(), identity, now);
            }
        }
        store.attach_timing(r.clone());
    }

    // ── explicit supersede of an unsealed attempt ───────────────────────
    if opts.supersede {
        if let Some(j) = journal.take() {
            supersede(w, &store, root, &j)?;
            let next = super::runtime_smoke::selection(opts.linux_host.as_deref())?;
            if j.sbx_selection.as_ref() != Some(&next) {
                println!(
                    "release SBX selection changed by SUPERSEDE: {:?} -> {:?}",
                    j.sbx_selection.as_ref().map(|s| &s.hosts),
                    next.hosts
                );
            }
            if let (Some(r), Some(old)) = (&rec, j.timing.as_ref()) {
                // The archived ledger moved away: restart this attempt
                // ledger, link old -> new, keep the lineage and its clock.
                let now = w.clock.now();
                let inv = r.identity().invocation_id;
                let next = lifecycle::new_meta(r.identity().context.kind, Some(old))?;
                r.attach(
                    &store.timing_path(),
                    lifecycle::identity_of(old, &inv, lifecycle::binding_of(&j, None)),
                    now,
                );
                r.record(
                    now,
                    EventInput::instant("preflight", "attempt.superseded")
                        .with_outcome(Outcome::Superseded)
                        .datum("successor_attempt_id", next.attempt_id.clone()),
                );
                r.bind(lifecycle::identity_of(&next, &inv, Default::default()), now);
            }
            // The new attempt keeps the claim chain (fast-forward).
            claim = w.forge.read_claim(&key)?;
            let generation = j.generation + 1;
            return start_new(
                w,
                opts,
                store,
                &repo,
                &owner,
                &version,
                &head.commit,
                linux_host,
                previous_owners,
                claim.map(|c| c.oid),
                generation,
                invoked,
            );
        }
    }

    match journal {
        None if superseding.is_some() => {
            let m = superseding.expect("checked");
            println!(
                "release: continuing SUPERSEDE of generation {} (archived at {})",
                m.generation, m.archive
            );
            start_new(
                w,
                opts,
                store,
                &repo,
                &owner,
                &version,
                &head.commit,
                linux_host,
                previous_owners,
                claim.map(|c| c.oid),
                m.generation + 1,
                invoked,
            )
        }
        None => start_new(
            w,
            opts,
            store,
            &repo,
            &owner,
            &version,
            &head.commit,
            linux_host,
            previous_owners,
            None,
            1,
            invoked,
        ),
        Some(j) => {
            let bytes = std::fs::read(store.path("plan.json"))
                .map_err(|e| Stop::new("state-corrupt", format!("plan.json: {e}")))?;
            let (plan, digest) = Plan::parse(&bytes)?;
            if digest != j.plan_sha256 {
                return Err(Stop::new(
                    "state-corrupt",
                    "plan.json differs from the pinned plan digest",
                ));
            }
            let frozen_linux_host = j.linux_host.clone();
            let mut ctx = Ctx {
                w,
                store,
                j,
                plan,
                repo,
                linux_host: frozen_linux_host,
                previous_owners,
                deferred: Vec::new(),
                retried: BTreeSet::new(),
                controller_sha256: controller_sha256(),
                hosts: BTreeMap::new(),
                invoked,
                sbx_workers: BTreeMap::new(),
                progress: None,
                fresh: false,
            };
            if let Some(m) = &ctx.j.timing {
                let previous = m.invocation_ids.last().cloned().unwrap_or_default();
                ctx.timing_event(
                    EventInput::instant("preflight", "attempt.resumed")
                        .datum("previous_invocation_id", previous)
                        .datum("previous_invocations", m.invocation_ids.len() as u64),
                );
            }
            super::runtime_smoke::selection_check(&ctx, opts.linux_host.as_deref())?;
            if linux_host.is_none()
                && ctx
                    .plan
                    .native
                    .iter()
                    .any(|n| n.host == "ssh" && !ctx.j.native.contains_key(&n.id))
            {
                return Err(Stop::new(
                    "linux-host-missing",
                    "the Linux native check is unfinished and no LINUX_HOST is set",
                ));
            }

            check_linux_destination(ctx.j.linux_host.as_deref(), linux_host.as_deref())?;
            if took_over {
                // Record the new owner (and keep the old one) before any mutation.
                ctx.update_claim(None)?;
            }
            resume_checks(&mut ctx)?;
            drive(&mut ctx)
        }
    }
}

fn controller_sha256() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| sha256_file(&p).ok())
        .unwrap_or_default()
}

fn remaining(j: &Journal, plan: &Plan) -> (BTreeSet<&'static str>, Vec<String>) {
    let phases = PHASES.iter().copied().filter(|p| !j.done(p)).collect();
    let natives = plan
        .native
        .iter()
        .filter(|n| j.native.get(&n.id).is_none_or(|r| r.outcome != "passed"))
        .map(|n| n.id.clone())
        .collect();
    (phases, natives)
}

fn resume_checks(ctx: &mut Ctx) -> Step {
    let progress = Progress::start(
        "preflight",
        &ctx.j.version,
        &ctx.j.commit,
        &ctx.store.path("logs/preflight.log").display().to_string(),
        &ctx.store.path("timings.jsonl").display().to_string(),
        true,
    );
    super::runtime_smoke::resume_identity(ctx)?;
    let recheck = ctx.timing_begin(EventInput::interval(
        "preflight",
        "resume.recheck",
        Default::default(),
    ));

    // Reuse a passed SBX check only for the same currently qualified CLI and identity.
    // Sealed evidence is immutable and publication retries need no native host.
    let sbx_id = crate::manifest::release_policy::SBX_NATIVE;
    if ctx.j.release.seal_sha256.is_none()
        && ctx
            .j
            .native
            .get(sbx_id)
            .is_some_and(|r| r.outcome == "passed")
    {
        let current = ctx.w.hosts.sbx_qualification()?;
        let old = ctx.j.native[sbx_id].sbx.clone().unwrap_or_default();
        if serde_json::to_value(&current).map_err(anyhow::Error::from)? != {
            let mut old = old;
            if let Some(o) = old.as_object_mut() {
                o.remove("cases");
                o.remove("ownership_sha256");
            }
            old
        } {
            // Verify old raw proof before invalidating it; tampering is a failure.
            super::phases::hosted::verify_sbx_retained(ctx)?;
            ctx.j.native.remove(sbx_id);
            let out = ctx.store.path(&format!("native/{sbx_id}"));
            let retained = ctx
                .store
                .path(&format!("native/{sbx_id}-previous-{}", random_id()?));
            std::fs::rename(out, retained).map_err(anyhow::Error::from)?;
            for phase in ["native", "seal", "confirm"] {
                ctx.j.phases.remove(phase);
            }
            ctx.save()?;
        }
    }
    let (phases, natives) = remaining(&ctx.j, &ctx.plan);
    let natives = if phases.contains("native") {
        natives
    } else {
        vec![]
    };
    let src = if phases.contains("dispatch") {
        ctx.source_dir()?
    } else {
        ctx.store.path("src")
    };
    let selected = ctx
        .j
        .sbx_selection
        .clone()
        .ok_or_else(|| Stop::new("state-corrupt", "missing frozen SBX selection"))?;
    let command = journal_command(&ctx.j, false);
    let root = ctx.store.dir.parent().expect("attempt has state root");
    let r = preflight::runner::run_checks(
        ctx.w,
        &preflight::runner::Request {
            mode: preflight::record::Mode::Admission,
            repo: &ctx.repo,
            scope: preflight::catalog::Scope {
                plan: &ctx.plan,
                remaining: &preflight::Remaining {
                    phases,
                    natives: natives.iter().map(String::as_str).collect(),
                },
                selection: &selected,
                sbx_records: &ctx.j.sbx_smoke,
                linux_host: ctx.linux_host.as_deref(),
                rehearsal: ctx.j.rehearsal,
            },
            version: &ctx.j.tag_name(),
            commit: &ctx.j.commit,
            plan_sha256: &ctx.j.plan_sha256,
            source_dir: &src,
            fixture_cache: &ctx.store.path("fixtures"),
            dir: &ctx.store.path("preflight"),
            cache: Some(&root.join("readiness-cache.json")),
            state_root: Some(root),
            command: &command,
            recorder: ctx.store.timing_recorder(),
        },
    )
    .and_then(|report| {
        ctx.j.preflight = Some(preflight_ref(&ctx.store, &report)?);
        ctx.save()
    });
    ctx.timing_end_with(
        recheck.as_deref(),
        match &r {
            Ok(()) => Outcome::Succeeded,
            Err(s) => lifecycle::outcome_of(s.kind),
        },
        r.as_ref().err().map(|s| s.code.as_str()),
        Data::new(),
    );
    progress.end(if r.is_ok() { "finished" } else { "blocked" });
    r
}

#[allow(clippy::too_many_arguments)]
fn start_new(
    w: &World,
    opts: &Options,
    store: Store,
    repo: &RepoInfo,
    owner: &str,
    version: &str,
    head_commit: &str,
    linux_host: Option<String>,
    previous_owners: Vec<Owner>,
    claim_parent: Option<String>,
    generation: u32,
    invoked: std::time::Instant,
) -> Step {
    let now = w.clock.now();
    let progress = Progress::start(
        "preflight",
        version,
        head_commit,
        &store.path("logs/preflight.log").display().to_string(),
        &store.path("timings.jsonl").display().to_string(),
        false,
    );
    // Timing: decision, context and attempt identity, then the admission
    // interval (`Journal::started` semantics) until preflight completes.
    let mut meta = store.timing_recorder().map(|r| {
        let id = r.identity();
        super::journal::TimingMeta {
            sample_id: id.sample_id,
            attempt_id: id.attempt_id,
            supersedes_attempt_id: id.supersedes_attempt_id,
            invocation_ids: vec![id.invocation_id],
            context: id.context,
            context_sha256: None,
        }
    });
    if let Some(m) = &meta {
        super::util::write_json(&store.path("admission-meta.json"), m)?;
    }
    let admission_span = match (store.timing_recorder(), meta.as_mut()) {
        (Some(r), Some(m)) => {
            if let Some(d) = opts.decided_at {
                r.record(now, lifecycle::decision(d));
            }
            let context = lifecycle::snapshot_context(w, &store, m);
            let id = r.identity();
            r.bind(
                lifecycle::identity_of(
                    m,
                    &id.invocation_id,
                    super::timing::Binding {
                        repository: Some(repo.full_name.clone()),
                        repository_id: Some(repo.id),
                        version: Some(version.into()),
                        commit: Some(head_commit.into()),
                        generation: Some(generation),
                        ..id.binding
                    },
                ),
                now,
            );
            r.record(now, context);
            r.record(
                now,
                EventInput::instant("admission", "attempt.opened")
                    .datum("generation", generation)
                    .datum(
                        "selected_sbx_hosts",
                        serde_json::to_value(
                            super::runtime_smoke::selection(opts.linux_host.as_deref())?.hosts,
                        )
                        .unwrap_or_default(),
                    ),
            );
            Some(r.begin(
                now,
                EventInput::interval("admission", "admission", Default::default()),
            ))
        }
        _ => None,
    };
    let admitted = (|| {
        // The nonce exists before admission so a disposable rehearsal's
        // `rehearsal-*` tag name is what admission and rule checks examine.
        let nonce = random_id()?[..8].to_string();
        let tag_name = if opts.rehearsal_repo.is_some() {
            format!("rehearsal-{version}-{nonce}")
        } else {
            version.to_string()
        };
        let (head, main) = preflight::admit(w, repo, version, &tag_name, opts.rehearse)?;
        let src = w.source.checkout(&head.commit, &store.path("src"))?;
        let bytes = w.tools.release_plan(&src)?;
        let (plan, plan_sha256) = Plan::parse(&bytes)?;
        if opts.supersede {
            super::runtime_smoke::supersede_admission(w, &store)?;
        }
        super::runtime_smoke::selection_in_plan(
            &plan,
            &super::runtime_smoke::selection(opts.linux_host.as_deref())?,
            &head.commit,
        )?;
        let all: BTreeSet<&'static str> = PHASES.iter().copied().collect();
        let natives: Vec<&str> = plan.native.iter().map(|n| n.id.as_str()).collect();
        if linux_host.is_none() && plan.native.iter().any(|n| n.host == "ssh") {
            return Err(Stop::new(
                "linux-host-missing",
                "the Linux native check needs a KVM host and no LINUX_HOST is set",
            ));
        }
        let selected = super::runtime_smoke::selection(opts.linux_host.as_deref())?;
        let command = recovery_command(
            &CommandParts {
                version,
                decided_at_raw: opts.decided_at_raw.as_deref(),
                explicit_linux_host: opts.linux_host.as_deref(),
                rehearse: opts.rehearse,
                rehearsal_repo: opts.rehearsal_repo.as_deref(),
                supersede_pending: store.path(SUPERSEDING).exists(),
            },
            false,
        );
        let root = store.dir.parent().expect("attempt has state root");
        let report = preflight::runner::run_checks(
            w,
            &preflight::runner::Request {
                mode: preflight::record::Mode::Admission,
                repo,
                scope: preflight::catalog::Scope {
                    plan: &plan,
                    remaining: &preflight::Remaining {
                        phases: all,
                        natives,
                    },
                    selection: &selected,
                    sbx_records: &BTreeMap::new(),
                    linux_host: linux_host.as_deref(),
                    rehearsal: opts.rehearse,
                },
                version: &tag_name,
                commit: &head.commit,
                plan_sha256: &plan_sha256,
                source_dir: &src,
                fixture_cache: &store.path("fixtures"),
                dir: &store.path("preflight"),
                cache: Some(&root.join("readiness-cache.json")),
                state_root: Some(root),
                command: &command,
                recorder: store.timing_recorder(),
            },
        )?;
        let preflight = preflight_ref(&store, &report)?;
        Ok((
            nonce,
            tag_name,
            head,
            main,
            bytes,
            plan,
            plan_sha256,
            preflight,
        ))
    })();
    if let (Some(r), Some(span)) = (store.timing_recorder(), &admission_span) {
        match &admitted {
            Ok(_) => r.end(w.clock.now(), span, Outcome::Succeeded, Data::new()),
            Err(s) => r.end_with_reason(
                w.clock.now(),
                span,
                lifecycle::outcome_of(s.kind),
                Some(&s.code),
                Data::new(),
            ),
        }
    }
    if let Err(s) = &admitted {
        store.log(
            "preflight",
            &format!("{}: {}; recovery: {}", s.code, s.message, s.remedy),
        );
    }
    let (nonce, _tag_name, head, main, bytes, plan, plan_sha256, preflight) = admitted?;
    progress.end("finished");
    if let Some(h) = &linux_host {
        w.source.config_set("awman.release.linuxHost", h);
    }
    super::util::write_atomic(&store.path("plan.json"), &bytes)?;
    // ── pin ─────────────────────────────────────────────────────────────
    let tree = w.source.tree(&head.commit)?;
    let operation = operation_key(
        repo.id,
        opts.rehearse,
        version,
        &head.commit,
        &plan_sha256,
        generation,
    );
    let push_ref = if opts.rehearse {
        format!("heads/rehearsal/{nonce}")
    } else {
        format!("heads/release/{version}")
    };
    let mut j = Journal {
        schema: SCHEMA,
        version: version.into(),
        repo: repo.full_name.clone(),
        repository_id: repo.id,
        rehearsal: opts.rehearse,
        disposable_repo: opts.rehearsal_repo.clone(),
        nonce,
        commit: head.commit.clone(),
        tree,
        base_main: main,
        push_ref,
        generation,
        operation,
        owner: owner.into(),
        plan_sha256,
        policy_sha256: plan.policy_sha256.clone(),
        manifest_sha256: plan.manifest_sha256.clone(),
        started: now,
        decided_at: opts.decided_at,
        invocations: Vec::new(),
        claim_oid: claim_parent,
        phases: BTreeMap::new(),
        ci: Default::default(),
        builds: BTreeMap::new(),
        native: BTreeMap::new(),
        sbx_selection: None,
        linux_host: linux_host.clone(),
        sbx_smoke: BTreeMap::new(),
        release: Default::default(),
        timing: None,
        native_stage: BTreeMap::new(),
        decided_at_raw: opts.decided_at_raw.clone(),
        preflight: Some(preflight),
    };
    j.sbx_selection = Some(super::runtime_smoke::selection(opts.linux_host.as_deref())?);
    if let Some(m) = meta.as_mut() {
        m.context.selection = lifecycle::selection_of(&j);
    }
    j.timing = meta;
    j.phases.insert(
        "preflight".into(),
        PhaseRecord {
            status: Status::Done,
            started: Some(now),
            finished: Some(w.clock.now()),
            error: None,
        },
    );
    j.phases.insert(
        "pin".into(),
        PhaseRecord {
            status: Status::Running,
            started: Some(w.clock.now()),
            ..Default::default()
        },
    );
    store.save(&j)?;
    // The new generation is pinned locally: the supersede is complete.
    match std::fs::remove_file(store.path(SUPERSEDING)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(Stop::new(
                "state-corrupt",
                format!("{}: {e}", store.path(SUPERSEDING).display()),
            ))
        }
        _ => {}
    }
    if let (Some(r), Some(m)) = (store.timing_recorder(), j.timing.as_ref()) {
        // The pinned inventory is what completeness is judged against.
        let now = w.clock.now();
        let binding = lifecycle::binding_of(&j, Some(&controller_sha256()));
        r.bind(
            lifecycle::identity_of(m, &r.identity().invocation_id, binding.clone()),
            now,
        );
        let inventory = super::timing::expected_path(&plan, m.context.selection);
        let mut pinned = EventInput::instant("pin", "attempt.pinned")
            .with_binding(binding)
            .datum("requirement_set", super::timing::REQUIREMENT_SET)
            .datum(
                "inventory",
                serde_json::to_value(&inventory).unwrap_or_default(),
            );
        if let Some(sel) = &j.sbx_selection {
            pinned = pinned.datum("selection_sha256", sel.sha256.clone()).datum(
                "selected_sbx_hosts",
                serde_json::to_value(&sel.hosts).unwrap_or_default(),
            );
        }
        r.record(now, pinned);
    }
    let mut ctx = Ctx {
        w,
        store,
        j,
        plan,
        repo: repo.clone(),
        linux_host,
        previous_owners,
        deferred: Vec::new(),
        retried: BTreeSet::new(),
        controller_sha256: controller_sha256(),
        hosts: BTreeMap::new(),
        invoked,
        sbx_workers: BTreeMap::new(),
        progress: None,
        fresh: true,
    };
    drive(&mut ctx)
}

fn finish_phase(ctx: &mut Ctx, phase: &str, span: Option<&str>) -> Step {
    let now = ctx.w.clock.now();
    let rec = ctx.j.phases.entry(phase.into()).or_default();
    rec.status = Status::Done;
    rec.finished = Some(now);
    rec.error = None;
    ctx.timing_end(span, Outcome::Succeeded, Data::new());
    if let Some(progress) = ctx.progress.take() {
        progress.end("finished");
    }
    ctx.save()
}

/// Completed phases whose external state could have changed are re-probed.
fn still_done(ctx: &mut Ctx, phase: &str) -> Step<bool> {
    let j = &ctx.j;
    Ok(match phase {
        "push" => {
            ctx.w.forge.get_ref(&j.push_ref)?.as_deref() == Some(j.commit.as_str())
                || j.done("land")
        }
        "collect" => {
            j.release.seal_sha256.is_some()
                || j.builds.iter().all(|(name, b)| {
                    b.sha256.as_ref().is_some_and(|sha| {
                        sha256_file(&ctx.store.path(&format!("assets/{name}")))
                            .ok()
                            .as_deref()
                            == Some(sha)
                    })
                })
        }
        "land" => {
            let main = ctx
                .w
                .forge
                .get_ref(&format!("heads/{}", ctx.repo.default_branch))?
                .unwrap_or_default();
            matches!(
                ctx.w.forge.compare(&main, &j.commit)?,
                super::forge::Ancestry::Identical | super::forge::Ancestry::Behind
            )
        }
        // The tag must still be annotated, at R, and carry this seal.
        "tag" => {
            let seal = super::phases::seal::load_seal(ctx)?.digest();
            ctx.w.forge.tag(&j.tag_name())?.is_some_and(|t| {
                t.annotated
                    && t.commit == j.commit
                    && super::evidence::tag_seal(&t.message).as_deref() == Some(seal.as_str())
            })
        }
        "publish" => {
            let id = j.release.draft_id;
            ctx.w
                .forge
                .releases()?
                .iter()
                .any(|r| Some(r.id) == id && !r.draft)
        }
        // Verified means a bound receipt *and* the public release still
        // holds exactly the sealed files; otherwise verification reruns
        // (read-only) and either rewrites the receipt or names the defect.
        "verify" => {
            let seal = super::phases::seal::load_seal(ctx)?;
            let receipt = super::evidence::check_receipt(
                &ctx.store.path("evidence/receipt.json"),
                &ctx.j,
                &seal,
            );
            if let Err(why) = &receipt {
                ctx.store.log("verify", &format!("re-verifying: {why}"));
            }
            let mut want: Vec<_> = seal
                .assets
                .iter()
                .map(|a| (a.name.clone(), a.asset_id))
                .collect();
            want.sort();
            let public = ctx
                .w
                .forge
                .releases()?
                .into_iter()
                .find(|r| Some(r.id) == ctx.j.release.draft_id && !r.draft)
                .map(|r| {
                    let mut have: Vec<_> =
                        r.assets.iter().map(|a| (a.name.clone(), a.id)).collect();
                    have.sort();
                    have
                });
            receipt.is_ok() && public.as_ref() == Some(&want)
        }
        _ => true,
    })
}

/// Run every phase from the first incomplete one, then record this
/// invocation in the timing ledger (design 7.12). A killed driver records
/// nothing, exactly like SIGKILL.
pub fn drive(ctx: &mut Ctx) -> Step {
    let result = drive_phases(ctx);
    super::runtime_smoke::drain(ctx);
    let still = super::phases::hosted::drain_natives(
        ctx,
        std::time::Duration::from_secs(super::native::staging::JOIN_SECONDS),
    );
    if ctx.w.interrupted().is_err() {
        ctx.event(&format!("cleanup: native worker drain finished; outstanding: {}; retained ownership reconciles on resume", still.join(", ")));
    }
    if matches!(&result, Err(s) if s.kind == Kind::Killed) {
        return result;
    }
    let now = ctx.w.clock.now();
    let outcome = match &result {
        Ok(()) => "done".to_string(),
        Err(s) => s.code.clone(),
    };
    let seconds = ctx.invoked.elapsed().as_secs_f64();
    let recorder = ctx.timing_recorder();
    // The actual UTC at entry when known; never reconstructed from the
    // monotonic clock against a (possibly virtual) wall clock.
    let started = recorder
        .as_ref()
        .map(Recorder::invocation_started)
        .unwrap_or_else(|| now - awman_time::Duration::milliseconds((seconds * 1000.0) as i64));
    if let (Some(r), Some(m)) = (&recorder, ctx.j.timing.as_mut()) {
        let id = r.identity().invocation_id;
        if !m.invocation_ids.contains(&id) {
            m.invocation_ids.push(id);
        }
    }
    if result.is_ok() && ctx.j.rehearsal {
        // REHEARSE=1 ends after its owned draft cleanup; never a publication.
        ctx.timing_event(EventInput::instant("cleanup", "prepublication.complete"));
    }
    ctx.j.invocations.push(super::journal::Invocation {
        started,
        monotonic_seconds: seconds,
        outcome: outcome.clone(),
    });
    let (minutes, missed) = ctx.j.target(now);
    if missed {
        // Never a reason to discard work: completed phases stay recorded and
        // the stop (if any) keeps its own recovery instruction.
        ctx.timing(
            "target",
            "missed",
            &format!("{minutes} min > {} min", super::journal::TARGET_MINUTES),
        );
    }
    ctx.save()?;
    if result.is_ok() {
        print_timings(ctx);
    }
    result
}

fn drive_phases(ctx: &mut Ctx) -> Step {
    // A repaired controller may resume an attempt (design 3.8); record which.
    ctx.store.log(
        "preflight",
        &format!("controller sha256 {}", ctx.controller_sha256),
    );
    // `pin` ends when the remote claim exists; a driver killed between the
    // journal write and the claim creates it on resume.
    if !ctx.j.done("pin") {
        let span = ctx.timing_begin(EventInput::interval("pin", "phase", Default::default()));
        ctx.progress = Some(Progress::start(
            "pin",
            &ctx.j.version,
            &ctx.j.commit,
            &ctx.store.path("logs/pin.log").display().to_string(),
            &ctx.store.path("timings.jsonl").display().to_string(),
            !ctx.fresh,
        ));
        ctx.w.forge.checkpoint("pin")?;
        if let Err(e) = ctx.update_claim(None) {
            ctx.timing_end_with(
                span.as_deref(),
                lifecycle::outcome_of(e.kind),
                Some(&e.code),
                Data::new(),
            );
            return Err(if e.code == "state-foreign" {
                Stop::new(
                    "attempt-locked",
                    format!("another controller claimed {} first", ctx.j.version),
                )
            } else {
                e
            });
        }
        finish_phase(ctx, "pin", span.as_deref())?;
    }
    let rehearsal_skips = ["confirm", "land", "tag", "publish", "verify"];
    for &phase in PHASES {
        if phase == "preflight" || phase == "pin" {
            continue;
        }
        if ctx.j.rehearsal && rehearsal_skips.contains(&phase) {
            continue;
        }
        if ctx.j.done(phase) {
            if !matches!(
                phase,
                "push" | "collect" | "land" | "tag" | "publish" | "verify"
            ) {
                ctx.timing_event(
                    EventInput::reuse(phase, "phase", Default::default())
                        .datum("reason", "completed in an earlier invocation"),
                );
                if phase == "confirm" {
                    super::phases::seal::confirm_reused(ctx);
                }
                continue;
            }
            let probe = Progress::start(
                phase,
                &ctx.j.version,
                &ctx.j.commit,
                &ctx.store
                    .path(&format!("logs/{phase}.log"))
                    .display()
                    .to_string(),
                &ctx.store.path("timings.jsonl").display().to_string(),
                true,
            );
            if still_done(ctx, phase)? {
                probe.end("retained");
                ctx.timing_event(
                    EventInput::reuse(phase, "phase", Default::default())
                        .datum("reason", "re-probed and retained"),
                );
                continue;
            }
            probe.end("reopening");
        }
        ctx.w.interrupted()?;
        let now = ctx.w.clock.now();
        let rec = ctx.j.phases.entry(phase.into()).or_default();
        let resumed = rec.status != Status::Pending;
        rec.status = Status::Running;
        rec.started.get_or_insert(now);
        let span = ctx.timing_begin(EventInput::interval(phase, "phase", Default::default()));
        ctx.progress = Some(Progress::start(
            phase,
            &ctx.j.version,
            &ctx.j.commit,
            &ctx.store
                .path(&format!("logs/{phase}.log"))
                .display()
                .to_string(),
            &ctx.store.path("timings.jsonl").display().to_string(),
            resumed,
        ));
        ctx.save()?;
        let result = ctx
            .w
            .forge
            .checkpoint(phase)
            .and_then(|_| super::phases::run(ctx, phase, span.as_deref()));
        match result {
            Ok(()) => finish_phase(ctx, phase, span.as_deref())?,
            Err(stop) if stop.kind == Kind::Killed => {
                // Like SIGKILL: nothing more is recorded.
                if let Some(progress) = ctx.progress.take() {
                    progress.end("interrupted");
                }
                return Err(stop);
            }
            Err(stop) => {
                if let Some(progress) = ctx.progress.take() {
                    progress.end("blocked");
                }
                let rec = ctx.j.phases.entry(phase.into()).or_default();
                rec.status = if stop.kind == Kind::Failed {
                    Status::Failed
                } else {
                    Status::Blocked
                };
                rec.error = Some(super::journal::ErrorRecord {
                    code: stop.code.clone(),
                    message: stop.message.clone(),
                    remedy: stop.remedy.clone(),
                });
                ctx.timing_end_with(
                    span.as_deref(),
                    lifecycle::outcome_of(stop.kind),
                    Some(&stop.code),
                    Data::new(),
                );
                ctx.save()?;
                return Err(stop);
            }
        }
    }
    Ok(())
}

fn print_timings(ctx: &Ctx) {
    let (minutes, missed) = ctx.j.target(ctx.w.clock.now());
    println!(
        "release {}: {} in {} min{}",
        ctx.j.version,
        if ctx.j.rehearsal {
            "rehearsal complete (nothing published)"
        } else if ctx.j.disposable_repo.is_some() {
            "disposable-repository rehearsal published and verified (rehearsal-* tag only)"
        } else {
            "published and verified"
        },
        minutes,
        if ctx.j.decided_at.is_some() {
            " since the recorded decision"
        } else {
            " since admission"
        }
    );
    if missed {
        println!(
            "  performance target MISSED: {minutes} min > {} min (the release itself is complete; see the timing ledger)",
            super::journal::TARGET_MINUTES
        );
    }
    let active: f64 = ctx.j.invocations.iter().map(|i| i.monotonic_seconds).sum();
    println!(
        "  {} invocation(s), {active:.0} s of controller time (monotonic)",
        ctx.j.invocations.len()
    );
    for p in PHASES {
        if let Some(r) = ctx.j.phases.get(*p) {
            if let (Some(s), Some(f)) = (r.started, r.finished) {
                println!("  {p:<10} {:>6} s", (f - s).num_seconds());
            }
        }
    }
    println!("  timings: {}", ctx.store.path("timings.jsonl").display());
    let health = ctx.store.timing_health();
    if health.dirty {
        // The release itself is complete; only its measurement is not.
        println!(
            "  timing: INCOMPLETE ({})",
            health
                .reasons
                .first()
                .map(String::as_str)
                .unwrap_or("ledger health dirty")
        );
    }
}

/// Marker for a supersede whose successor generation has not pinned yet.
const SUPERSEDING: &str = "superseding.json";

#[derive(serde::Serialize, serde::Deserialize)]
struct Superseding {
    schema: u32,
    version: String,
    commit: String,
    generation: u32,
    archive: String,
    #[serde(default)]
    timing: Option<super::journal::TimingMeta>,
}

fn load_superseding(store: &Store) -> Step<Option<Superseding>> {
    let path = store.path(SUPERSEDING);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| Stop::new("state-corrupt", format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Stop::new(
            "state-corrupt",
            format!("{}: {e}", path.display()),
        )),
    }
}

/// Keep the old attempt's record; delete only its owned, unsealed draft.
fn supersede(w: &World, store: &Store, root: &StateRoot, j: &Journal) -> Step {
    if j.release.seal_sha256.is_some() || j.done("seal") || w.forge.tag(&j.tag_name())?.is_some() {
        return Err(Stop::new(
            "supersede-refused",
            format!("{} is sealed or tagged; its bytes cannot change", j.version),
        ));
    }
    super::runtime_smoke::cleanup_attempt(w, store, j)?;
    let base = format!(
        "superseded-{}-{}-g{}",
        j.version,
        &j.commit[..8],
        j.generation
    );
    // Never merge into (or overwrite) an earlier archive of the same generation.
    let mut archive = root.root.join(&base);
    while archive.exists() {
        archive = root.root.join(format!("{base}-{}", &random_id()?[..8]));
    }
    // Written before anything is destroyed: if the new selection is not
    // admitted, the next invocation continues this supersede instead of
    // rebuilding the archived attempt from its still-current claim.
    let marker = Superseding {
        schema: 1,
        version: j.version.clone(),
        commit: j.commit.clone(),
        generation: j.generation,
        archive: archive.display().to_string(),
        timing: j.timing.clone(),
    };
    super::util::write_atomic(
        &store.path(SUPERSEDING),
        &serde_json::to_vec_pretty(&marker).map_err(anyhow::Error::from)?,
    )?;
    if let Some(id) = j.release.draft_id {
        let marker = super::evidence::draft_marker(&j.operation);
        if w.forge
            .releases()?
            .iter()
            .any(|r| r.id == id && r.draft && r.body.contains(&marker))
        {
            w.forge.delete_release(id)?;
        }
    }
    std::fs::create_dir_all(&archive).map_err(anyhow::Error::from)?;
    let archived = |from: PathBuf, to: PathBuf| -> Step {
        match std::fs::rename(&from, &to) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Stop::new(
                "state-corrupt",
                format!(
                    "supersede could not archive {} to {}: {e}",
                    from.display(),
                    to.display()
                ),
            )),
        }
    };
    preflight::runner::reconcile_all(w, &store.path("preflight"))?;
    // Timing context, health and the ledger move with the archived state.
    for f in [
        "state.json",
        "plan.json",
        "admission-meta.json",
        "timings.jsonl",
        super::timing::HEALTH_FILE,
        lifecycle::CONTEXT_SNAPSHOT,
    ] {
        archived(store.path(f), archive.join(f))?;
    }
    for d in [
        "assets",
        "kits",
        "native",
        "sbx-smoke",
        "sbx-admission",
        "preflight",
        "evidence",
        "ci",
        "logs",
    ] {
        archived(store.path(d), archive.join(d))?;
        super::util::private_dir(&store.path(d))?;
    }
    if store.path("src").exists() {
        w.source.remove_checkout(&store.path("src"));
    }
    store.log(
        "preflight",
        &format!(
            "superseded generation {} (archived at {})",
            j.generation,
            archive.display()
        ),
    );
    Ok(())
}

/// All recovery surfaces share the same ordered, shell-quoted command.
pub struct CommandParts<'a> {
    pub version: &'a str,
    pub decided_at_raw: Option<&'a str>,
    pub explicit_linux_host: Option<&'a str>,
    pub rehearse: bool,
    pub rehearsal_repo: Option<&'a str>,
    pub supersede_pending: bool,
}
pub fn recovery_command(p: &CommandParts<'_>, supersede: bool) -> String {
    fn arg(v: &str) -> String {
        if v.chars()
            .all(|c| c.is_ascii_alphanumeric() || "@._-:/+".contains(c))
        {
            v.into()
        } else {
            format!("'{}'", v.replace('\'', "'\\''"))
        }
    }
    let mut cmd = format!("make release VERSION={}", arg(p.version));
    if let Some(d) = p.decided_at_raw {
        cmd.push_str(&format!(" DECIDED_AT={}", arg(d)));
    }
    if let Some(h) = p.explicit_linux_host {
        cmd.push_str(&format!(" LINUX_HOST={}", arg(h)));
    }
    if p.rehearse {
        cmd.push_str(" REHEARSE=1");
    }
    if let Some(r) = p.rehearsal_repo {
        cmd.push_str(&format!(" REHEARSAL_REPO={}", arg(r)));
    }
    if supersede || p.supersede_pending {
        cmd.push_str(" SUPERSEDE=1");
    }
    cmd
}
pub(crate) fn journal_command(j: &Journal, supersede: bool) -> String {
    let raw = j
        .decided_at_raw
        .clone()
        .or_else(|| j.decided_at.map(|d| d.to_rfc3339()));
    recovery_command(
        &CommandParts {
            version: &j.version,
            decided_at_raw: raw.as_deref(),
            explicit_linux_host: j
                .sbx_selection
                .as_ref()
                .and_then(|s| s.hosts.iter().find(|h| h.host == "ssh"))
                .and_then(|h| h.destination.as_deref()),
            rehearse: j.rehearsal,
            rehearsal_repo: j.disposable_repo.as_deref(),
            supersede_pending: false,
        },
        supersede,
    )
}
fn exact_recovery(w: &World, root: &StateRoot, opts: &Options, mut stop: Stop) -> Stop {
    let version = opts.version.clone().or_else(|| {
        w.source
            .head()
            .ok()
            .and_then(|h| preflight::version_at(w, &h.commit).ok())
    });
    let Some(version) = version else {
        return stop;
    };
    let store = Store::view(&root.version_dir(&state_dir_name(&version, opts.mode())));
    let j = store.load().ok().flatten();
    let sealed = j.as_ref().is_some_and(|j| j.release.seal_sha256.is_some());
    let terminal = super::error::needs_supersede(&stop.code) && j.is_some() && !sealed;
    let pending = store.path(SUPERSEDING).exists();
    let decision = super::timing::decision::load(&root.root, &version, opts.mode())
        .ok()
        .flatten();
    let raw = decision
        .as_ref()
        .map(|d| d.decided_at_raw.as_str())
        .or(opts.decided_at_raw.as_deref());
    let mut cmd = if let Some(j) = &j {
        journal_command(j, terminal || pending)
    } else {
        recovery_command(
            &CommandParts {
                version: &version,
                decided_at_raw: raw,
                explicit_linux_host: opts.linux_host.as_deref(),
                rehearse: opts.rehearse,
                rehearsal_repo: opts.rehearsal_repo.as_deref(),
                supersede_pending: pending,
            },
            terminal,
        )
    };
    if stop.code == "attempt-locked" {
        if let Some(owner) = stop
            .remedy
            .split("TAKEOVER=")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            cmd.push_str(&format!(" TAKEOVER={owner}"));
        }
    }
    // Keep the operator action and replace the generic command suffix once.
    let action = stop
        .remedy
        .split("make release")
        .next()
        .unwrap_or(&stop.remedy)
        .trim_end_matches([' ', ',', ';', ':', '\x60'])
        .trim_end_matches("run")
        .trim();
    let why = if sealed && super::error::needs_supersede(&stop.code) {
        "sealed identity cannot change; choose a new version after inspecting retained evidence; current identity resumes with"
    } else if terminal {
        "start one new attempt (source/kit or exact-byte evidence must be corrected)"
    } else if pending {
        "finish the one interrupted supersede (new generation not pinned yet)"
    } else {
        "resume with"
    };
    stop.remedy = format!(
        "{}{why}: {cmd}",
        if action.is_empty() {
            String::new()
        } else {
            format!("{action}; ")
        }
    );
    stop
}
fn preflight_ref(
    store: &Store,
    report: &preflight::record::PreflightReport,
) -> Step<super::journal::PreflightRef> {
    Ok(super::journal::PreflightRef {
        report_sha256: sha256_file(&store.path("preflight/report.json"))?,
        mode: "admission".into(),
        finished: report
            .finished
            .ok_or_else(|| Stop::new("state-corrupt", "unfinished admission report"))?,
    })
}

#[cfg(test)]
mod destination_tests {
    use super::*;

    #[test]
    fn a_saved_kvm_docker_destination_cannot_change_on_resume() {
        assert!(check_linux_destination(Some("build@A"), Some("build@A")).is_ok());
        let changed = check_linux_destination(Some("build@A"), Some("build@B")).unwrap_err();
        assert_eq!(changed.code, "linux-host-changed");
        assert_eq!(
            check_linux_destination(Some("build@A"), None)
                .unwrap_err()
                .code,
            "linux-host-changed"
        );
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    #[test]
    fn copyable_recovery_preserves_raw_decision_explicit_selection_and_modes() {
        let parts = CommandParts {
            version: "v1.2.3",
            decided_at_raw: Some("2026-12-10T10:00:00.000+00:00"),
            explicit_linux_host: Some("build@kvm1"),
            rehearse: true,
            rehearsal_repo: None,
            supersede_pending: false,
        };
        let command = recovery_command(&parts, false);
        assert_eq!(command, "make release VERSION=v1.2.3 DECIDED_AT=2026-12-10T10:00:00.000+00:00 LINUX_HOST=build@kvm1 REHEARSE=1");
        assert_eq!(
            recovery_command(&parts, true),
            format!("{command} SUPERSEDE=1")
        );
        let disposable = CommandParts {
            rehearse: false,
            rehearsal_repo: Some("example/rehearsal"),
            explicit_linux_host: None,
            ..parts
        };
        assert!(recovery_command(&disposable, false).ends_with(" REHEARSAL_REPO=example/rehearsal"));
        assert!(!recovery_command(&disposable, false).contains("LINUX_HOST"));
    }
}
