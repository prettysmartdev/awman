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
    /// `WITHOUT_IMAGES`: images that failed in this attempt's image run and
    /// that this release goes out without. Given each time, never inherited.
    pub without_images: Vec<String>,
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
    pub progress: Option<Progress>,
    pub fresh: bool,
    /// `WITHOUT_IMAGES` of this invocation.
    pub without_images: Vec<String>,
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
        if self.j.schema != SCHEMA {
            return Err(super::legacy::read_only());
        }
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
        // A published release can have late images here, which only this
        // branch records. Every write replaces the whole tree.
        if self.j.release.seal_sha256.is_some() && seal.is_none() {
            let current = self.w.forge.read_claim(&key)?;
            for (name, bytes) in current.map(|c| c.files).unwrap_or_default() {
                if name.starts_with(super::evidence::LATE_IMAGE_PREFIX) {
                    files.insert(name, bytes);
                }
            }
        }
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

pub(super) fn parse_claim(c: &super::forge::Claim) -> Step<ClaimDoc> {
    let bytes = c.files.get("claim.json").ok_or_else(|| {
        Stop::new(
            "state-foreign",
            format!("claim {} has no claim.json", c.oid),
        )
    })?;
    let doc = super::legacy::claim(bytes)?;
    let plan = c
        .files
        .get("plan.json")
        .ok_or_else(|| Stop::new("state-corrupt", "claim has no plan"))?;
    super::legacy::plan(plan, doc.schema, &doc.plan_sha256, &doc.policy_sha256)?;
    match (doc.seal_sha256.as_deref(), c.files.get("seal.json")) {
        (None, None) => {}
        (Some(hash), Some(bytes)) if super::util::sha256(bytes) == hash => {
            let seal: super::evidence::Seal = serde_json::from_slice(bytes)
                .map_err(|e| Stop::new("state-corrupt", format!("claim seal: {e}")))?;
            if seal.schema != 1
                || seal.commit != doc.commit
                || seal.tree != doc.tree
                || seal.version != doc.version
                || seal.repository_id != doc.repository_id
                || seal.plan_sha256 != doc.plan_sha256
                || seal.policy_sha256 != doc.policy_sha256
                || Some(seal.release_id) != doc.draft_id
            {
                return Err(Stop::new(
                    "seal-mismatch",
                    "claim and seal identities differ",
                ));
            }
        }
        _ => {
            return Err(Stop::new(
                "seal-mismatch",
                "missing or inconsistent claim seal",
            ))
        }
    }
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
    let p = super::legacy::plan(plan, doc.schema, &doc.plan_sha256, &doc.policy_sha256)?;
    super::legacy::retained_files(store, doc)?;
    if doc.schema == SCHEMA {
        super::util::write_atomic(&store.path("plan.json"), plan)?;
    }
    let mut j = Journal {
        schema: doc.schema,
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
        linux_host: doc.linux_host.clone(),
        release: Default::default(),
        timing: None,
        native_stage: BTreeMap::new(),
        decided_at_raw: doc.decided_at_raw.clone(),
        preflight: None,
        images_run: None,
        images: BTreeMap::new(),
        images_tag_check: None,
        images_tag: None,
        images_tagged: BTreeSet::new(),
        images_left_out: doc.images_left_out.clone(),
    };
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
    if let Some(run) = doc.images_run {
        j.images_run = Some(super::journal::ImagesRun {
            dispatch: super::journal::Dispatch {
                key: j.key("images"),
                acked: true,
                run_id: Some(run),
                ..Default::default()
            },
            ..Default::default()
        });
    }
    j.release.draft_id = doc.draft_id;
    if doc.schema == 1 {
        // Identity only. Never download a legacy draft or adopt its results.
        j.release.seal_sha256 = doc.seal_sha256.clone();
        return Ok(j);
    }
    if let (Some(seal_sha), Some(seal)) = (&doc.seal_sha256, claim.files.get("seal.json")) {
        if super::util::sha256(seal) != *seal_sha {
            return Err(Stop::new(
                "seal-mismatch",
                "the claim's seal.json does not match its recorded digest",
            ));
        }
        let path = store.path("evidence/seal.json");
        if path.try_exists().map_err(anyhow::Error::from)? && sha256_file(&path)? != *seal_sha {
            return Err(Stop::new(
                "seal-mismatch",
                "retained seal differs from claim",
            ));
        }
        super::util::write_atomic(&path, seal)?;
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
    if !dest.try_exists().map_err(anyhow::Error::from)? {
        w.forge.download_asset(sealed.asset_id, &dest)?;
    }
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
    j.native = serde_json::from_value(ev["native"].clone())
        .map_err(|e| Stop::new("seal-mismatch", format!("native evidence: {e}")))?;
    if let Some(images) = ev.get("images") {
        j.images = serde_json::from_value(images["items"].clone())
            .map_err(|e| Stop::new("seal-mismatch", format!("image evidence: {e}")))?;
        if let Some(run) = &mut j.images_run {
            run.run_attempt = images["run_attempt"].as_u64().unwrap_or(0) as u32;
        }
    }
    if ev != super::evidence::release_evidence(j)
        || j.native.len() != plan.native.len()
        || !plan
            .native
            .iter()
            .all(|n| j.native.get(&n.id).is_some_and(|r| r.outcome == "passed"))
        || !super::phases::images::complete(plan, j)
        || seal.images != super::phases::images::sealed(plan, j)
        || seal.images_left_out != j.images_left_out
    {
        return Err(Stop::new(
            "seal-mismatch",
            "sealed evidence differs from the pinned contract or claim",
        ));
    }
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
    let mut superseding = load_superseding(&store)?;
    let recovering_supersede = superseding.is_some();
    if journal.as_ref().is_some_and(|j| {
        j.version != version
            || j.mode() != opts.mode()
            || j.repository_id != repo.id
            || j.repo != repo.full_name
    }) {
        return Err(Stop::new(
            "state-foreign",
            "journal is for another version, mode or repository",
        ));
    }
    let key = claim_key(&version, opts.mode(), &owner);
    let claim = w.forge.read_claim(&key)?;
    bootstrap.end("finished");
    let mut previous_owners = Vec::new();
    let mut took_over = false;

    // ── identity recovery ────────────────────────────────────────────────
    if let Some(c) = &claim {
        let mut doc = parse_claim(c)?;
        if doc.version != version || doc.mode != opts.mode() || doc.repository_id != repo.id {
            return Err(Stop::new(
                "state-foreign",
                "claim is for another version, mode or repository",
            ));
        }
        if doc.schema == 1 && doc.seal_sha256.is_some() {
            return Err(super::legacy::read_only());
        }
        if doc.schema == 1 && journal.as_ref().is_some_and(|j| j.schema == 1) {
            super::legacy::compare_selection(&store, c)?;
        }
        if let Some(m) = &superseding {
            if doc.generation == m.generation + 1 && doc.schema == SCHEMA {
                // CAS succeeded, but the response or the local checkpoint was lost.
                superseding = None;
            } else {
                m.check_parent(c, &doc)?;
            }
        }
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
                if superseding.as_ref().is_some_and(|m| {
                    j.generation == m.generation + 1
                        && !j.done("pin")
                        && j.schema == SCHEMA
                        && j.claim_oid.as_deref() == Some(&c.oid)
                }) => {}
            Some(j)
                if j.commit != doc.commit
                    || j.generation != doc.generation
                    || j.schema != doc.schema
                    || j.operation != doc.operation
                    || j.plan_sha256 != doc.plan_sha256
                    || j.policy_sha256 != doc.policy_sha256
                    || doc.seal_sha256.is_some() && j.release.seal_sha256 != doc.seal_sha256
                    || j.tree != doc.tree
                    || j.nonce != doc.nonce
                    || j.push_ref != doc.push_ref
                    || j.base_main != doc.base_main
                    || doc.draft_id.is_some() && doc.draft_id != j.release.draft_id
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
                m.check_parent(c, &doc)?;
            }
            None => {
                let mut j = rebuild(w, c, &doc, &store, &repo, w.clock.now())?;
                j.owner = owner.clone();
                if j.schema == SCHEMA {
                    store.save(&j)?;
                }
                journal = Some(j);
            }
        }
        if let Some(j) = journal.as_mut() {
            j.owner = owner.clone();
            j.claim_oid = Some(c.oid.clone());
        }
    } else if superseding.as_ref().is_some_and(|m| m.claim_oid.is_some()) {
        return Err(Stop::new(
            "state-foreign",
            "archived claim disappeared during supersede",
        ));
    } else if let Some(j) = &journal {
        if j.claim_oid.is_some() {
            return Err(Stop::new(
                "state-foreign",
                format!("the remote claim for {version} disappeared; another operator may have abandoned it"),
            )
            .with_remedy(format!("inspect the release, then make release-abandon VERSION={version} to start over")));
        }
    }

    if let Some(j) = journal.as_ref() {
        if j.schema == 1 {
            super::legacy::guard(w, &store, j, opts.supersede)?;
        } else {
            check_retained_evidence(&store, j)?;
        }
    } else if superseding.is_none()
        && [
            "plan.json",
            "evidence/seal.json",
            "evidence/receipt.json",
            "evidence/release-evidence.json",
        ]
        .iter()
        .any(|path| store.path(path).exists())
    {
        return Err(Stop::new(
            "state-corrupt",
            "orphaned pinned release state, restore its original claim or journal",
        ));
    }
    super::legacy::ownership(&store)?;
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
        journal_raw
            .as_deref()
            .or_else(|| superseding.as_ref()?.decided_at_raw.as_deref()),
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

    // Archive schema 1 before attaching a recorder. Its ledger and journal
    // must remain byte-for-byte historical, even on a failed supersede.
    if let Some(m) = &superseding {
        if m.schema == 1 && !opts.supersede {
            return Err(Stop::new(
                "legacy-unsealed",
                "legacy supersede found, use SUPERSEDE=1 to continue",
            ));
        }
        if m.version != version
            || journal
                .as_ref()
                .is_some_and(|j| j.generation != m.generation + 1 || j.schema != SCHEMA)
        {
            return Err(Stop::new(
                "state-corrupt",
                "supersede marker contradicts attempt",
            ));
        }
        delete_archived_draft(w, m)?;
    }
    if journal.as_ref().is_some_and(|j| j.schema == 1) {
        let j = journal.take().expect("legacy");
        if !store.path("plan.json").exists() {
            let plan = claim
                .as_ref()
                .and_then(|c| c.files.get("plan.json"))
                .ok_or_else(|| Stop::new("state-corrupt", "lost legacy plan"))?;
            super::util::write_atomic(&store.path("plan.json"), plan)?;
        }
        supersede(w, &store, root, &j, claim.as_ref())?;
        superseding = load_superseding(&store)?;
    }
    if let Some(previous) = previous_owners.last().filter(|_| took_over) {
        store.log(
            "preflight",
            &format!("explicit takeover from {}", previous.id),
        );
    }
    // ── timing identity ──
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
                            let m = lifecycle::new_meta(kind, None)?;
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

    if !opts.without_images.is_empty()
        && (opts.supersede || superseding.is_some() || journal.is_none())
    {
        return Err(Stop::new(
            "without-images-refused",
            "this is a new attempt: only an image that failed in its own image run can be left out",
        ));
    }

    // ── explicit supersede of an unsealed attempt ───────────────────────
    if opts.supersede && !recovering_supersede && superseding.is_none() {
        if let Some(j) = journal.take() {
            supersede(w, &store, root, &j, claim.as_ref())?;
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
            // Use the parent OID already authenticated, even across cleanup.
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
                progress: None,
                fresh: false,
                without_images: opts.without_images.clone(),
            };
            if let Some(m) = &ctx.j.timing {
                let previous = m.invocation_ids.last().cloned().unwrap_or_default();
                ctx.timing_event(
                    EventInput::instant("preflight", "attempt.resumed")
                        .datum("previous_invocation_id", previous)
                        .datum("previous_invocations", m.invocation_ids.len() as u64),
                );
            }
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
            super::phases::images::check_choice(&ctx)?;
            resume_checks(&mut ctx)?;
            drive(&mut ctx)
        }
    }
}

/// The digest of this program's file, read once: every invocation in one
/// process is the same controller.
fn controller_sha256() -> String {
    static DIGEST: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DIGEST
        .get_or_init(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| sha256_file(&p).ok())
                .unwrap_or_default()
        })
        .clone()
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
    let recheck = ctx.timing_begin(EventInput::interval(
        "preflight",
        "resume.recheck",
        Default::default(),
    ));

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
                linux_host: ctx.linux_host.as_deref(),
                rehearsal: ctx.j.rehearsal,
                publishes_images: ctx.j.publishes_images(),
            },
            version: &ctx.j.tag_name(),
            commit: &ctx.j.commit,
            plan_sha256: &ctx.j.plan_sha256,
            source_dir: &src,
            fixture_cache: &ctx.store.path("fixtures"),
            dir: &ctx.store.path("preflight"),
            cache: Some(&root.join("readiness-cache.json")),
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
                EventInput::instant("admission", "attempt.opened").datum("generation", generation),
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
        let all: BTreeSet<&'static str> = PHASES.iter().copied().collect();
        let natives: Vec<&str> = plan.native.iter().map(|n| n.id.as_str()).collect();
        if linux_host.is_none() && plan.native.iter().any(|n| n.host == "ssh") {
            return Err(Stop::new(
                "linux-host-missing",
                "the Linux native check needs a KVM host and no LINUX_HOST is set",
            ));
        }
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
                    linux_host: linux_host.as_deref(),
                    rehearsal: opts.rehearse,
                    publishes_images: !opts.rehearse && opts.rehearsal_repo.is_none(),
                },
                version: &tag_name,
                commit: &head.commit,
                plan_sha256: &plan_sha256,
                source_dir: &src,
                fixture_cache: &store.path("fixtures"),
                dir: &store.path("preflight"),
                cache: Some(&root.join("readiness-cache.json")),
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
        linux_host: linux_host.clone(),
        release: Default::default(),
        timing: None,
        native_stage: BTreeMap::new(),
        decided_at_raw: opts.decided_at_raw.clone(),
        preflight: Some(preflight),
        images_run: None,
        images: BTreeMap::new(),
        images_tag_check: None,
        images_tag: None,
        images_tagged: BTreeSet::new(),
        images_left_out: Vec::new(),
    };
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
    if let (Some(r), Some(m)) = (store.timing_recorder(), j.timing.as_ref()) {
        // The pinned inventory is what completeness is judged against.
        let now = w.clock.now();
        let binding = lifecycle::binding_of(&j, Some(&controller_sha256()));
        r.bind(
            lifecycle::identity_of(m, &r.identity().invocation_id, binding.clone()),
            now,
        );
        let inventory = super::timing::expected_path(&plan);
        let pinned = EventInput::instant("pin", "attempt.pinned")
            .with_binding(binding)
            .datum("requirement_set", super::timing::REQUIREMENT_SET)
            .datum(
                "inventory",
                serde_json::to_value(&inventory).unwrap_or_default(),
            );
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
        progress: None,
        fresh: true,
        without_images: Vec::new(),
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
                }) && super::phases::images::retained(ctx)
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
            }) && super::phases::images::all_tagged(ctx)?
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
    if ctx.j.schema != SCHEMA || ctx.plan.schema != super::plan::SCHEMA {
        return Err(Stop::new("state-corrupt", "cannot drive a legacy release"));
    }
    let result = drive_phases(ctx);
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
    clear_marker(&ctx.store)?;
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
    for l in &ctx.j.images_left_out {
        println!(
            "  WITHOUT {}: {}; to add it: {}",
            l.name,
            l.reason,
            super::phases::images::late_command(&ctx.j.version, &l.name)
        );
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
#[serde(deny_unknown_fields)]
struct Superseding {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    parent_schema: Option<u32>,
    #[serde(default)]
    claim_oid: Option<String>,
    #[serde(default)]
    operation: Option<String>,
    #[serde(default)]
    decided_at_raw: Option<String>,
    #[serde(default)]
    draft_id: Option<u64>,
    schema: u32,
    version: String,
    commit: String,
    generation: u32,
    archive: String,
    #[serde(default)]
    timing: Option<super::journal::TimingMeta>,
}

impl Superseding {
    fn check_parent(&self, c: &super::forge::Claim, doc: &ClaimDoc) -> Step {
        if doc.generation != self.generation
            || doc.commit != self.commit
            || doc.version != self.version
            || doc.seal_sha256.is_some()
            || self.parent_schema != Some(doc.schema)
            || self.operation.as_ref() != Some(&doc.operation)
            || self.claim_oid.as_ref() != Some(&c.oid)
        {
            return Err(Stop::new(
                "state-foreign",
                "claim changed since the interrupted supersede",
            ));
        }
        Ok(())
    }
}

fn clear_marker(store: &Store) -> Step {
    match std::fs::remove_file(store.path(SUPERSEDING)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Stop::new("state-corrupt", e.to_string())),
    }
}

fn load_superseding(store: &Store) -> Step<Option<Superseding>> {
    let path = store.path(SUPERSEDING);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let mut m: Superseding = serde_json::from_slice(&bytes)
                .map_err(|e| Stop::new("state-corrupt", format!("supersede marker: {e}")))?;
            let archive = Store::view(std::path::Path::new(&m.archive));
            if !matches!(m.schema, 1 | SCHEMA)
                || !valid_version(&m.version)
                || m.generation == 0
                || m.generation == u32::MAX
                || archive.dir.parent() != store.dir.parent()
                || !archive
                    .dir
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("superseded-"))
            {
                return Err(Stop::new(
                    "state-corrupt",
                    "invalid or unsupported supersede marker",
                ));
            }
            if m.schema == SCHEMA {
                let saved: serde_json::Value =
                    super::util::read_json(&archive.path("archived.json")).map_err(|e| {
                        Stop::new(
                            "state-corrupt",
                            format!("incomplete supersede archive: {e:#}"),
                        )
                    })?;
                if saved != serde_json::to_value(&m).map_err(anyhow::Error::from)? {
                    return Err(Stop::new(
                        "state-corrupt",
                        "supersede marker differs from archive",
                    ));
                }
            }
            let archived = archive.load()?;
            if m.schema == 1 {
                let old = archived
                    .as_ref()
                    .ok_or_else(|| Stop::new("state-corrupt", "missing legacy archive"))?;
                if old.schema != 1
                    || old.version != m.version
                    || old.commit != m.commit
                    || old.generation != m.generation
                    || old.release.seal_sha256.is_some()
                    || old.release.tag
                    || old.release.published
                {
                    return Err(super::legacy::read_only());
                }
                m.parent_schema = Some(old.schema);
                m.operation = Some(old.operation.clone());
                m.claim_oid = old.claim_oid.clone();
                m.draft_id = old.release.draft_id;
                m.tag_name = old.tag_name();
                m.decided_at_raw = old
                    .decided_at_raw
                    .clone()
                    .or_else(|| old.decided_at.map(|d| d.to_rfc3339()));
            }
            let parent = if let Some(j) = archived {
                ClaimDoc::identity(&j)
            } else {
                let bytes = std::fs::read(archive.path("claim.json")).map_err(|e| {
                    Stop::new("state-corrupt", format!("missing archived claim: {e}"))
                })?;
                let doc = super::legacy::claim(&bytes)?;
                super::legacy::retained_files(&archive, &doc)?;
                doc
            };
            if m.parent_schema != Some(parent.schema)
                || m.operation.as_ref() != Some(&parent.operation)
                || m.generation != parent.generation
                || m.commit != parent.commit
                || m.version != parent.version
                || m.draft_id != parent.draft_id
                || parent.seal_sha256.is_some()
                || !archive.path("plan.json").is_file()
            {
                return Err(Stop::new(
                    "state-corrupt",
                    "supersede archive contradicts its marker",
                ));
            }
            if m.parent_schema == Some(1) {
                super::legacy::ownership(&archive)?;
            }
            Ok(Some(m))
        }

        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Stop::new(
            "state-corrupt",
            format!("{}: {e}", path.display()),
        )),
    }
}

/// Keep the old attempt's record; delete only its owned, unsealed draft.
pub(super) fn supersede(
    w: &World,
    store: &Store,
    root: &StateRoot,
    j: &Journal,
    claim: Option<&super::forge::Claim>,
) -> Step {
    if j.release.seal_sha256.is_some() || j.done("seal") || w.forge.tag(&j.tag_name())?.is_some() {
        return Err(Stop::new(
            "supersede-refused",
            format!("{} is sealed or tagged; its bytes cannot change", j.version),
        ));
    }
    super::native::cleanup_attempt(w, store, j)?;
    preflight::runner::reconcile_all(w, &store.path("preflight"))?;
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
    // Written before anything is destroyed: if the successor attempt is not
    // admitted, the next invocation continues this supersede instead of
    // rebuilding the archived attempt from its still-current claim.
    let marker = Superseding {
        tag_name: j.tag_name(),
        schema: SCHEMA,
        parent_schema: Some(j.schema),
        operation: Some(j.operation.clone()),
        claim_oid: j.claim_oid.clone(),
        draft_id: j.release.draft_id,
        decided_at_raw: j
            .decided_at_raw
            .clone()
            .or_else(|| j.decided_at.map(|d| d.to_rfc3339())),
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
    super::util::private_dir(&archive)?;
    if let Some(c) = claim {
        super::util::write_atomic(&archive.join("claim.json"), &c.files["claim.json"])?;
    }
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
    for d in super::legacy::DIRS {
        archived(store.path(d), archive.join(d))?;
    }
    for d in [
        "assets",
        "kits",
        "native",
        "fixtures",
        "preflight",
        "evidence",
        "ci",
        "logs",
    ] {
        archived(store.path(d), archive.join(d))?;
        super::util::private_dir(&store.path(d))?;
    }
    super::util::write_json(&archive.join("archived.json"), &marker)?;
    if w.forge
        .read_claim(&claim_key(&j.version, j.mode(), &j.owner))?
        .as_ref()
        != claim
    {
        return Err(Stop::new("state-foreign", "claim changed during archival"));
    }
    delete_archived_draft(w, &marker)?;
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
            explicit_linux_host: j.linux_host.as_deref(),
            rehearse: j.rehearsal,
            rehearsal_repo: j.disposable_repo.as_deref(),
            supersede_pending: false,
        },
        supersede,
    )
}
fn exact_recovery(w: &World, root: &StateRoot, opts: &Options, mut stop: Stop) -> Stop {
    if stop.code.starts_with("legacy-")
        || stop.code == "state-corrupt"
        || stop.code == "seal-mismatch"
    {
        return stop;
    }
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

fn delete_archived_draft(w: &World, m: &Superseding) -> Step {
    if m.parent_schema == Some(1)
        && (w.forge.tag(&m.tag_name)?.is_some()
            || w.forge
                .releases()?
                .iter()
                .any(|r| r.tag == m.tag_name && !r.draft))
    {
        return Err(super::legacy::read_only());
    }
    if let (Some(id), Some(op)) = (m.draft_id, &m.operation) {
        if let Some(r) = w.forge.releases()?.iter().find(|r| r.id == id) {
            if !r.draft || !r.body.contains(&super::evidence::draft_marker(op)) {
                return Err(Stop::new(
                    "supersede-refused",
                    "archived draft was published or changed ownership",
                ));
            }
            w.forge.delete_release(id)?;
        }
    }
    Ok(())
}

pub(super) fn check_retained_evidence(store: &Store, j: &Journal) -> Step {
    let path = store.path("evidence/release-evidence.json");
    if path.try_exists().map_err(anyhow::Error::from)? {
        let ev: serde_json::Value = super::util::read_json(&path)?;
        if ev != super::evidence::release_evidence(j) {
            return Err(Stop::new(
                "state-corrupt",
                "release-evidence.json differs from the pinned schema or identity",
            ));
        }
    }
    Ok(())
}

/// A read-only lookup must never create a new clone identity.
pub(super) fn retained_claim(
    w: &World,
    store: &Store,
    version: &str,
    mode: &str,
) -> Step<Option<(super::forge::Claim, ClaimDoc)>> {
    let key = if mode == "rehearsal" {
        let path = store.dir.parent().expect("release root").join("owner-id");
        let Ok(owner) = std::fs::read_to_string(path) else {
            return Ok(None);
        };
        if owner.trim().len() != 32 || !owner.trim().bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Stop::new("state-corrupt", "invalid owner id"));
        }
        claim_key(version, mode, owner.trim())
    } else {
        claim_key(version, mode, "")
    };
    let Some(c) = w.forge.read_claim(&key)? else {
        return Ok(None);
    };
    let doc = parse_claim(&c)?;
    if doc.version != version || doc.mode != mode || doc.repository_id != w.forge.repo()?.id {
        return Err(Stop::new(
            "state-foreign",
            "claim is for another version, mode or repository",
        ));
    }
    Ok(Some((c, doc)))
}
