//! uv-backed wheel-closure computation (spec-uv-restructure.md, milestone 1).
//!
//! Replaces the cascade/resolvo mirror-solver's *closure-computation* role
//! with `uv` run as a subprocess:
//!
//! 1. Synthesize an ephemeral uv project (`pyproject.toml`) whose
//!    `[project.dependencies]` are the bundle's root requirements and whose
//!    `[tool.uv] constraint-dependencies` mirror the workspace's conda pins
//!    (name-mapped pypi<-conda), so uv resolves the PyPI side compatibly
//!    with conda — exactly pixi's conda-first handoff.
//! 2. `uv lock` the project, then `uv export --format pylock.toml` with
//!    `--no-emit-package <name>` per conda-routed package.
//! 3. Parse the PEP 751 pylock into the closure/lock shapes the
//!    materialization path consumes (`crate::lock::LockWheel`), selecting ONE
//!    wheel per package by tag priority (`crate::pypi::score_wheel`).
//!
//! Constraint *provenance* is load-bearing: every generated constraint line
//! carries a record of the conda source package it came from
//! (`constraints.provenance.json`), so a `uv lock` conflict can be
//! attributed to the offending conda pin. A proven transitive exact pin that
//! contradicts a precise workspace-solved conda fact is retried with that
//! fact as a graph-wide uv override; every other conflict is reported for
//! `retread solve` unchanged.
//!
//! uv is the only resolver: this closure computation runs unconditionally
//! for every bundle with uv-resolvable roots (v4.4.0; the `retread-resolver`
//! knob and the historical cascade/resolvo mirror-solver are both gone).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use uv_pep508::{MarkerEnvironment, MarkerTree, Requirement};

use crate::constraint::{Authority, Provenance, authority};
use crate::lock::{LockWheel, Origin};
use crate::pypi::{ResolutionTarget, WheelTarget, normalized_python_minor};
use crate::relax::{
    CondaMatchSpec, CondaName, CondaTarget, NameMap, PypiKey, canonical_conda_name,
};

/// Env var overriding the uv binary path (spec §2.5).
pub const UV_BIN_ENV: &str = "RETREAD_UV";

/// Env var uv reads for its cache lock-wait budget, in seconds.
pub const UV_LOCK_TIMEOUT_ENV: &str = "UV_LOCK_TIMEOUT";

/// Lock-wait budget retread hands a uv child when the caller declared none.
///
/// One `pixi lock` fans several `pixi-build-retread` backends at a single
/// shared uv cache. A cold sdist build holds
/// `<uv-cache>/sdists-v9/pypi/<name>/<version>/.lock` for as long as the
/// build takes, and uv's built-in 300 s default expires under a sibling's
/// wait (`Timeout (300s) when waiting for lock`), aborting the whole lock.
/// A cold multi-env lock legitimately holds an sdist lock for many minutes,
/// and retread — not its caller — spawns those uv processes, so retread owns
/// the budget.
pub const DEFAULT_UV_LOCK_TIMEOUT_SECS: &str = "3600";

/// A child-process builder retread can stamp uv environment onto. Implemented
/// for both the blocking and the tokio `Command`, since retread spawns uv
/// through both.
pub trait UvCommandEnv {
    fn set_uv_env(&mut self, key: &str, value: &OsStr);
}

impl UvCommandEnv for std::process::Command {
    fn set_uv_env(&mut self, key: &str, value: &OsStr) {
        self.env(key, value);
    }
}

impl UvCommandEnv for tokio::process::Command {
    fn set_uv_env(&mut self, key: &str, value: &OsStr) {
        self.env(key, value);
    }
}

/// Give a uv child its lock-wait budget: the caller's `UV_LOCK_TIMEOUT` when
/// they set one, otherwise [`DEFAULT_UV_LOCK_TIMEOUT_SECS`].
pub fn apply_uv_lock_budget<C: UvCommandEnv>(command: &mut C) {
    apply_uv_lock_budget_with(command, std::env::var_os(UV_LOCK_TIMEOUT_ENV));
}

fn apply_uv_lock_budget_with<C: UvCommandEnv>(command: &mut C, inherited: Option<OsString>) {
    let value = inherited
        .filter(|declared| !declared.is_empty())
        .unwrap_or_else(|| OsString::from(DEFAULT_UV_LOCK_TIMEOUT_SECS));
    command.set_uv_env(UV_LOCK_TIMEOUT_ENV, &value);
}

/// Env var CPython reads for the seed of its string hash.
pub const PYTHON_HASH_SEED_ENV: &str = "PYTHONHASHSEED";

/// The interpreter hash seed retread pins on EVERY child that can reach a
/// PEP 517 build backend — the sdist/path/git wheel builds, the resolver
/// children that prepare an sdist's metadata, and the build-requirements
/// resolve.
///
/// ORDER-1 measured why, on job `order1-hashseed` 5980068 (node2336, CPython
/// 3.9.21). `gym` 0.26.2's `setup.py` declares eight extras as literal lists
/// and then composes two more out of a Python set —
/// `list(set(itertools.chain.from_iterable(map(lambda g: extras[g], group))))`
/// — and `list(set(...))` over `str` is randomised PER PROCESS unless this
/// variable is pinned. FIVE processes with the seed unset produced FIVE
/// DIFFERENT orders for `testing` and `all`; THREE with `PYTHONHASHSEED=0`
/// produced ONE; and the three extras declared as literal lists came back
/// identical in all EIGHT — the control that separates "a set serialised in
/// hash order" from "the whole file is unstable".
///
/// Nothing downstream re-sorts it: every container on the requires-dist path
/// preserves document order (`wheel::read_requires_dist`, `emit_pypi`'s
/// `BTreeMap`, `wheel_rewrite`'s in-place drop-only rewrite, `courier::stage`,
/// uv's `ResolutionMetadata::parse`, pixi's
/// `convert_uv_requirements_to_pep508`), so an unpinned seed reorders 24
/// `requires_dist` lines of a lock whose resolution did not move by one
/// package. A lock whose bytes are not a function of its resolution cannot be
/// compared between two runs, and that comparison is what every proof in this
/// campaign rests on.
///
/// `0`, not a random-but-recorded value: it is the one seed a later reader can
/// reproduce without first finding the log that recorded it.
pub const REPRODUCIBLE_PYTHON_HASH_SEED: &str = "0";

/// Pin [`REPRODUCIBLE_PYTHON_HASH_SEED`] on a child that may run Python.
///
/// Unconditional, and deliberately NOT shaped like [`apply_uv_lock_budget`]:
/// an inherited `PYTHONHASHSEED` is not a caller expressing a preference, it
/// is exactly the defect — the ambient value in every one of these jobs is
/// unset, and unset means random.
pub fn apply_reproducible_python_hash_seed<C: UvCommandEnv>(command: &mut C) {
    command.set_uv_env(
        PYTHON_HASH_SEED_ENV,
        OsStr::new(REPRODUCIBLE_PYTHON_HASH_SEED),
    );
}

/// Marker appended to `retread-drop-deps` override entries so uv removes
/// the name from the resolution graph entirely (spec AMENDMENT A3: the
/// documented uv idiom for dependency removal — an override with an
/// unmatchable environment marker).
pub const DROP_MARKER: &str = "python_version < '0'";

// ---------------------------------------------------------------------------
// Request / provenance types
// ---------------------------------------------------------------------------

/// Provenance of one generated constraint line: which conda package (and
/// which manifest/lock source) produced it. Keyed by PyPI name in
/// [`ConstraintSet::provenance`]. Serialized shape matches spec §2.2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConstraintProvenance {
    /// The emitted PEP 508 constraint line, e.g. `torch==2.10.0`.
    pub constraint: String,
    /// Conda package name the constraint was derived from (pre name-map).
    pub conda_name: String,
    /// Conda version/spec string as declared by the source.
    pub conda_version: String,
    /// Where the pin was read from: `"manifest"` or `"pixi.lock"`.
    pub source: String,
    /// Environment the pin belongs to (e.g. `"default"`).
    pub env: String,
    /// Typed origin used to derive constraint authority centrally.
    #[serde(default)]
    pub provenance: Provenance,
}

/// Generated constraint lines + their provenance, keyed by PyPI name.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConstraintSet {
    /// PEP 508 constraint lines for `[tool.uv] constraint-dependencies`.
    pub constraints: Vec<String>,
    /// PyPI name -> provenance for every line in `constraints`.
    pub provenance: BTreeMap<String, ConstraintProvenance>,
    /// Constraint lines synthesized only to keep an already-routed package's
    /// PyPI selection stable during the next uv round. These are solver
    /// bookkeeping, not authoritative user/workspace requirements, and must
    /// not become hard requirements if joint validation later un-routes the
    /// package.
    #[serde(skip)]
    pub auto_route_constraint_indices: BTreeSet<usize>,
}

impl ConstraintSet {
    /// p6n. Swap the LEARNED workspace-conda-fact half of this set for a
    /// freshly derived one, leaving every other line (declared facts,
    /// sibling pins, CUDA family, deps-from floors) exactly where it is.
    ///
    /// A learned fact is a `name==version` line, so a second pass cannot
    /// simply ADD its version: `protobuf==7.35.1` and `protobuf==5.29.3`
    /// together are unsatisfiable. The stale line has to come out, and it is
    /// identified by provenance (`LEARNED_WORKSPACE_FACT_SOURCE`), never by
    /// re-parsing the line text.
    ///
    /// `auto_route_constraint_indices` indexes INTO `constraints`, so it is
    /// remapped rather than cleared: dropping it would let a routed package's
    /// stabilizing pin be mistaken for an authoritative requirement.
    pub fn replace_learned_workspace_facts(&mut self, relearned: ConstraintSet) {
        let stale: BTreeSet<String> = self
            .provenance
            .iter()
            .filter(|(_, prov)| prov.source == LEARNED_WORKSPACE_FACT_SOURCE)
            .map(|(name, _)| name.clone())
            .collect();
        let stale_lines: BTreeSet<String> = stale
            .iter()
            .filter_map(|name| self.provenance.get(name))
            .map(|prov| prov.constraint.clone())
            .collect();
        let mut index_map: BTreeMap<usize, usize> = BTreeMap::new();
        let mut kept: Vec<String> = Vec::with_capacity(self.constraints.len());
        for (old_index, line) in self.constraints.iter().enumerate() {
            if stale_lines.contains(line) {
                continue;
            }
            index_map.insert(old_index, kept.len());
            kept.push(line.clone());
        }
        self.auto_route_constraint_indices = self
            .auto_route_constraint_indices
            .iter()
            .filter_map(|old| index_map.get(old).copied())
            .collect();
        self.constraints = kept;
        for name in &stale {
            self.provenance.remove(name);
        }
        for (name, prov) in relearned.provenance {
            if self.provenance.contains_key(&name) {
                // A declared fact or an operator pin already owns this name;
                // a learned float never overwrites intent (same rule
                // `learned_fact_constraints` applies through `already`).
                continue;
            }
            if !self.constraints.contains(&prov.constraint) {
                self.constraints.push(prov.constraint.clone());
            }
            self.provenance.insert(name, prov);
        }
    }
}

/// Precise conda-side provider eligible to satisfy one PyPI dependency before
/// uv's first lock. Construction requires a typed workspace fact; routing
/// aliases and prior selections are never ownership authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceCondaProvider {
    pub pypi_name: PypiKey,
    pub conda_name: CondaName,
    pub version: String,
    pub provenance: Provenance,
}

/// The single pre-lock representation of "the consuming workspace already
/// supplies this dependency". Direct workspace PyPI ownership uses the same
/// graph-wide marker as an explicit drop. Mapped conda ownership is exposed
/// to uv as an exact local wheel plus an additive constraint, so uv itself
/// validates every hidden upstream range before the package can be omitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceOwnedProvider {
    WorkspacePypi,
    WorkspaceConda {
        conda_name: CondaName,
        version: String,
        provenance: Provenance,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceOwnedPlan {
    pub providers: BTreeMap<PypiKey, WorkspaceOwnedProvider>,
}

impl WorkspaceOwnedPlan {
    pub fn dropped_without_uv(&self) -> BTreeSet<String> {
        self.providers
            .iter()
            .filter_map(|(name, provider)| {
                matches!(provider, WorkspaceOwnedProvider::WorkspacePypi)
                    .then(|| name.as_str().to_string())
            })
            .collect()
    }

    fn conda_providers(&self) -> impl Iterator<Item = (&PypiKey, &CondaName, &str, &Provenance)> {
        self.providers.iter().filter_map(|(name, provider)| {
            let WorkspaceOwnedProvider::WorkspaceConda {
                conda_name,
                version,
                provenance,
            } = provider
            else {
                return None;
            };
            Some((name, conda_name, version.as_str(), provenance))
        })
    }
}

/// Everything needed to synthesize + solve one (bundle, python, platform)
/// closure.
#[derive(Debug, Clone)]
pub struct UvClosureRequest {
    /// Bundle (conda output) name; used for the project name and messages.
    pub bundle: String,
    /// Target python `X.Y` (e.g. `"3.12"`).
    pub python_version: String,
    /// Target conda subdir (e.g. `"linux-64"`).
    pub conda_subdir: String,
    /// PEP 508 root requirements (the bundle's `[retread-wheels]` entries).
    pub dependencies: Vec<String>,
    /// Typed origins for roots whose authority differs from an ordinary uv
    /// root, keyed by canonical PyPI name. In particular, an exact
    /// `retread-deps-from` root remains advisory after uv selects it.
    pub dependency_provenance: BTreeMap<String, Provenance>,
    /// Conda pins as uv constraints, with provenance.
    pub constraints: ConstraintSet,
    /// PEP 508 `override-dependencies` lines (user `retread-overrides`
    /// translated, plus `retread-drop-deps` unmatchable markers).
    pub overrides: Vec<String>,
    /// Names excluded from the exported closure (conda-routed;
    /// `--no-emit-package` + authoritative post-parse filter).
    pub no_emit_packages: Vec<String>,
    /// Simple-index chain, in priority order. Public PyPI last.
    pub index_urls: Vec<String>,
    /// retread-built wheels satisfying in-project names:
    /// entry name -> absolute path. Resolution rejects relative paths before
    /// inspecting or mutating its project/cache namespace,
    /// emitted as `[tool.uv.sources]` path sources.
    pub built_wheel_sources: BTreeMap<String, PathBuf>,
    /// Self-heal repairs injected as EXPLICIT first-party `name==version`
    /// entries in the synthesized project's `dependencies` (see
    /// [`with_sdist_heal`]): canonical pypi name -> exact resolved
    /// version. Two heal classes need first-party status:
    /// * transitive PRERELEASE pins -- uv's `if-necessary-or-explicit`
    ///   policy only honors a pre-release specifier declared first-party;
    /// * heal-BUILT sdist wheels -- a `[tool.uv.sources]` path entry only
    ///   applies to the project's OWN requirements, so a wheel built for
    ///   a TRANSITIVE dependency is invisible to the resolver ("not found
    ///   in the package registry") unless the name is also a direct
    ///   dependency (isaac-pack repro: `idna-ssl==1.1.0`, required only
    ///   by isaacsim-kernel, re-failed the healed relock identically).
    ///
    /// Empty on the green path; kept out of the user's manifest (the
    /// synthesized project is ephemeral).
    pub explicit_pins: BTreeMap<String, String>,
    /// Structured workspace-owned providers applied before the first lock.
    /// This is the sole ownership/drop state; effective constraints,
    /// overrides, local provider wheels, no-emit arguments, fingerprints,
    /// and downstream `auto_dropped` evidence are derived from it.
    pub workspace_owned: WorkspaceOwnedPlan,
    /// Append `--offline` to uv invocations (replay mode).
    pub offline: bool,
}

/// A computed closure: index wheels in lock shape + the name->version pin
/// map (the seam consumed by the legacy materialization path as a locked
/// closure until the M3 seam swap).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct UvDependencyEdge {
    /// PEP 503-normalized package that declares the dependency.
    pub parent: String,
    /// PEP 503-normalized package named by the dependency.
    pub child: String,
}

/// The complete selected-package adjacency retained from `uv.lock`.
///
/// Unlike the exported pylock closure, this includes routed/no-emit packages,
/// so diagnostics can walk from a conflicting emitted leaf back through the
/// exact resolution graph that introduced it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UvDependencyGraph {
    /// Canonical parent-to-child edges selected into the lock.
    pub edges: BTreeSet<UvDependencyEdge>,
    /// Canonical package name -> version selected by uv.
    pub selected_versions: BTreeMap<String, String>,
    /// Canonical deps-from root name -> effective PEP 440 input specifiers.
    ///
    /// This is diagnostic-only request context. Deps-from roots can be absent
    /// from `[retread-wheels]` while still being the outermost package a user
    /// can constrain. Effective overrides replace the root requirement here,
    /// while constraints remain additive, matching the request uv solved.
    pub deps_from_root_requirements: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct UvClosure {
    /// One selected index wheel per resolved package, lock-shaped.
    pub wheels: Vec<LockWheel>,
    /// PEP 503-normalized name -> resolved version for every package in
    /// the exported closure (including packages whose artifact selection
    /// belongs to retread's own built wheels).
    pub pins: BTreeMap<String, String>,
    /// uv version that produced this closure.
    pub uv_version: String,
    /// spec-uv-restructure M2: packages the auto-route loop moved out of
    /// the wheel closure onto the conda side. Empty when auto-route is
    /// off (or the plain [`compute_closure`] driver was used).
    pub auto_routed: Vec<AutoRoutedPackage>,
    /// Workspace-owned packages removed from the wheel side after a
    /// validated conda route. Unlike `auto_routed`, these are not emitted as
    /// run dependencies of the generated pack: the consuming workspace
    /// already declares and supplies them. This is ephemeral build evidence,
    /// never persisted as part of an [`AutoRoutedPackage`].
    pub auto_dropped: BTreeSet<String>,
    /// Effective typed uv inputs for the exact request that produced this
    /// closure. `None` is reserved for parser-only/test closures that did not
    /// cross the request-aware solve boundary; route planning then derives the
    /// same map from its visible request.
    pub effective_input_requirements: Option<BTreeMap<String, Vec<AutoRouteInputRequirement>>>,
    /// Full dependency adjacency and selected versions parsed from `uv.lock`,
    /// including packages omitted from the exported wheel closure.
    pub dependency_graph: UvDependencyGraph,
}

// ---------------------------------------------------------------------------
// Auto-route (spec-uv-restructure M2): probe-driven conda routing filter
// ---------------------------------------------------------------------------

/// One auto-routed package: excluded from the wheel closure, provided by
/// a conda channel instead. Recorded so the backend emits it as a conda
/// run-dependency of the stub package.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AutoRouteInputRole {
    /// A direct/root requirement.
    #[default]
    Requirement,
    /// An additive uv constraint.
    Constraint,
    /// A uv override, which replaces ordinary dependency requirements.
    Override,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoRouteInputRequirement {
    /// PEP 440 specifiers from an active uv input (empty means any version).
    /// This is distinct from the version uv happened to select.
    pub specifiers: String,
    /// Human-readable origin retained for source-rich un-route conflicts.
    pub source: String,
    /// Typed origin used to derive authority when a route is restored.
    ///
    /// Older persisted route records predate this field. Their semantic role
    /// is normalized by [`Self::effective_provenance`] at the restore
    /// boundary; newly produced records always carry an explicit provenance.
    #[serde(default)]
    pub provenance: Provenance,
    /// uv semantic role. Overrides replace ordinary requirements; constraints
    /// remain additive in either case.
    #[serde(default)]
    pub role: AutoRouteInputRole,
}

impl AutoRouteInputRequirement {
    /// Bridge persisted pre-provenance records into the typed model.
    ///
    /// A missing provenance deserializes as `IndexWheelMetadata`. For legacy
    /// constraint/override records, the retained uv role supplies the missing
    /// origin. Any explicit non-default provenance wins unchanged. Authority
    /// is still derived only by [`authority`], never by this compatibility
    /// normalization.
    pub fn effective_provenance(&self) -> Provenance {
        match (&self.provenance, self.role) {
            (Provenance::IndexWheelMetadata, AutoRouteInputRole::Constraint) => {
                Provenance::UvConstraint
            }
            (Provenance::IndexWheelMetadata, AutoRouteInputRole::Override) => {
                Provenance::UvOverride
            }
            _ => self.provenance.clone(),
        }
    }
}

/// Which mechanism emitted an auto-route. DIAGNOSTICS ONLY: nothing in the
/// resolution path may read this field to decide anything. It exists because
/// a run dependency that entered the emitted set through `bundle.auto_routed`
/// is structurally invisible to wheel-`Requires-Dist` attribution, so an
/// advertised-vs-rebuilt run-dependency mismatch could only ever report the
/// offending name as `UNATTRIBUTED` -- which is exactly the state that forced
/// four rounds of guessing about `zipp`/`virtualenv` (see
/// `RETREAD_NONDETERMINISM_AUDIT.md`). Tagging every route at its single
/// construction site makes the NEXT occurrence name its own vector.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RouteOrigin {
    /// Origin not recorded: a route deserialized from a heal-facts ledger
    /// written before this field existed. Never produced by live code.
    #[default]
    Unknown,
    /// Discovered by the normal auto-route fixpoint sweep
    /// ([`plan_auto_route_round`]).
    Fixpoint,
    /// Discovered by the sdist-only self-heal's rung-1 conda probe
    /// ([`with_sdist_heal`]).
    SdistHeal,
    /// Replayed from the persisted heal-facts ledger, i.e. this route was NOT
    /// re-derived by the current resolution -- it was spliced in from disk.
    PersistedFacts,
}

impl RouteOrigin {
    /// Stable short label for error text and logs. Matches the Rust variant
    /// name so a tag seen in a build failure greps straight to its source.
    pub fn label(self) -> &'static str {
        match self {
            RouteOrigin::Unknown => "Unknown",
            RouteOrigin::Fixpoint => "Fixpoint",
            RouteOrigin::SdistHeal => "SdistHeal",
            RouteOrigin::PersistedFacts => "PersistedFacts",
        }
    }
}

impl std::fmt::Display for RouteOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoRoutedPackage {
    /// PEP 503-canonical PyPI name (closure-side identity).
    pub pypi_name: String,
    /// Conda package name it routes to (name-mapped; identity fallback).
    pub conda_name: String,
    /// The closure's resolved PyPI version the conda side must satisfy.
    pub pypi_version: String,
    /// Conda version of the matching build on the channel.
    pub conda_version: String,
    /// `<channel_url>/<subdir>` the match was found on.
    pub channel: String,
    /// Active root/constraint/override/self-heal inputs that governed uv's
    /// selection for this package. Empty means the selected PyPI version was
    /// only solver output and may be used as a soft restoration preference.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_requirements: Vec<AutoRouteInputRequirement>,
    /// Which mechanism emitted this route. Diagnostics only -- see
    /// [`RouteOrigin`]. Serde-defaulted so heal-facts ledgers written before
    /// the field existed still deserialize (as [`RouteOrigin::Unknown`]).
    #[serde(default)]
    pub origin: RouteOrigin,
}

/// Configuration for the auto-route loop.
#[derive(Debug, Clone)]
pub struct AutoRouteOptions {
    /// Master switch (`auto-route` in `[package.build.config]`; default on).
    pub enabled: bool,
    /// Which candidates the routing sweep may move to conda.
    /// `PreferCondaValidated` considers every candidate but accepts only
    /// fact-validated routes; `Minimal` caps eligibility at the ABI/binary
    /// whitelist (see [`route_policy_admits`]); `Aggressive` preserves the
    /// legacy route-anything-conda-has behavior.
    ///
    /// NOTE: the struct `Default` here is `Aggressive` (so the extensive
    /// pre-v4.6 unit-test matrix keeps exercising the legacy sweep it was
    /// written against); the PRODUCTION default comes from the config
    /// layer (`crate::config::RoutePolicy::default()` =
    /// `PreferCondaValidated`), which the handler wires in explicitly.
    pub route_policy: crate::config::RoutePolicy,
    /// v4.6 Part A: extra canonical PyPI names admitted to routing under
    /// `Minimal` (`retread-route-include`), beyond the built-in whitelist.
    pub route_include: BTreeSet<String>,
    /// Canonical PyPI names the user opted OUT of auto-routing
    /// (`keep-pypi`). Never routed, no probe issued.
    pub keep_pypi: BTreeSet<String>,
    /// Canonical PyPI names that must stay in the closure regardless of
    /// conda availability: the bundle's own root entries and retread-built
    /// wheels. Routing a root to conda would hollow out the pack.
    pub protected: BTreeSet<String>,
    /// Effective pypi -> conda target map (user retread-name-map + fallback
    /// table + parselmouth merge). Missing names use the identity mapping;
    /// disabled entries are never routed or probed.
    pub name_map: NameMap,
    /// Canonical PyPI names the self-healing un-route step must NEVER
    /// move back to the wheel closure (`force-conda`), even when the
    /// co-installability solve names them in an unsat core. The user
    /// asserts these must ship as conda run-deps; a persisting conflict
    /// then fails the workspace lock loudly instead of silently
    /// reverting to the wheel.
    pub force_conda: BTreeSet<String>,
    /// Workspace/system ABI-anchor conda pins (`cuda-version`,
    /// `python_abi`, ...), keyed by canonical conda name -> the raw
    /// consuming-env spec (`"==12.8"`), surfaced from
    /// `WorkspaceManifest::consuming_env_dependencies` -- the same source
    /// the proactive cuda-major capping already reads. Checked at route
    /// time by [`route_metadata_consistent`] against a candidate build's
    /// own conda `depends`, so a routed build requiring an anchor version
    /// the env can't provide (conda-only, hence invisible to the pypi
    /// closure) is refused up front instead of surfacing as a ladder
    /// conflict one iteration later. Empty in tests/probes that don't
    /// supply it -- the check then simply has no anchor to contradict.
    pub abi_anchor_pins: BTreeMap<String, String>,
    /// Exact conda name -> version selected identically by every precise
    /// consuming environment, restricted to packages directly declared by
    /// all of them. When the co-install check is unsat and names a routed
    /// package present here at a different version, the route is harmonized
    /// to this agreed fact. Ambiguous ownership, transitive-only names,
    /// failed solves, or cross-environment disagreement leave the name out;
    /// the un-route fallback then behaves exactly as before.
    pub workspace_conda_versions: BTreeMap<String, String>,
    /// Stable digest of the concrete per-environment conda facts used to
    /// validate routing. It participates in the persisted heal-facts stamp so
    /// a changed workspace solution cannot replay stale routes.
    pub workspace_fact_fingerprint: String,
}

impl Default for AutoRouteOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            // Legacy sweep semantics for bare test/probe construction; the
            // production path wires the config-layer default (`Minimal`)
            // explicitly. See the `route_policy` field doc.
            route_policy: crate::config::RoutePolicy::Aggressive,
            route_include: BTreeSet::new(),
            keep_pypi: BTreeSet::new(),
            protected: BTreeSet::new(),
            name_map: BTreeMap::new(),
            force_conda: BTreeSet::new(),
            abi_anchor_pins: BTreeMap::new(),
            workspace_conda_versions: BTreeMap::new(),
            workspace_fact_fingerprint: String::new(),
        }
    }
}

/// v4.6 Part A routing-policy gate: may this (pypi name, mapped conda
/// name) candidate be auto-routed to conda?
///
/// `PreferCondaValidated` and `Aggressive` admit every name; the former is
/// subsequently required to pass the fact-validation gates. `Minimal`
/// admits only:
/// - python / python_abi (the interpreter ABI itself),
/// - the torch family (torch, pytorch, pytorch-gpu, pytorch-cpu,
///   torchvision, torchaudio -- checked on BOTH the pypi and the mapped
///   conda spelling, so a `torch -> pytorch-gpu` name-map edge is
///   covered from either side),
/// - the cuda-* family (cuda-version, cuda-toolkit, cudatoolkit, ...),
/// - the pack's explicit `retread-route-include` entries, and
/// - `force-conda` entries (the user asserts these must be conda).
///
/// Everything else ships as a PyPI wheel via the courier -- per-env
/// versions, no conda arbitration (the 43-run imprint campaign's repair
/// ladder empirically un-routed wrapt/moviepy/dm-tree/grpcio/cycler/
/// fsspec/huggingface-hub/...; the fixes converged on this whitelist).
pub fn route_policy_admits(pypi_name: &str, conda_name: &str, opts: &AutoRouteOptions) -> bool {
    if matches!(
        opts.route_policy,
        crate::config::RoutePolicy::PreferCondaValidated | crate::config::RoutePolicy::Aggressive
    ) {
        return true;
    }
    const WHITELIST: &[&str] = &[
        "python",
        "python_abi",
        "python-abi",
        "torch",
        "pytorch",
        "pytorch-gpu",
        "pytorch-cpu",
        "torchvision",
        "torchaudio",
    ];
    let admits_name = |n: &str| {
        WHITELIST.contains(&n) || n.starts_with("cuda-") || n == "cudatoolkit" || n == "cuda"
    };
    admits_name(pypi_name)
        || admits_name(conda_name)
        || opts.route_include.contains(pypi_name)
        || opts.route_include.contains(conda_name)
        || opts.force_conda.contains(pypi_name)
        || opts.force_conda.contains(conda_name)
}

/// Hard cap on auto-route discovery rounds (rounds that GROW the
/// routing set). Growth rounds are capped here; self-healing un-route
/// iterations (see [`auto_route_fixpoint_checked`]) are bounded
/// separately by the closure size, since each one strictly grows the
/// blocked set.
pub const AUTO_ROUTE_MAX_ROUNDS: usize = 5;

/// Per-round probe fan-out bound (matches `probe::probe_many`).
pub const AUTO_ROUTE_PROBE_CONCURRENCY: usize = 16;

/// A successful conda-route probe for the loop: mirrors
/// [`crate::probe::RouteHit`] (redeclared here so this module's loop is
/// testable without touching repodata).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteProbeHit {
    pub conda_version: String,
    pub channel: String,
    /// Route-time metadata-consistency check (prevention for the
    /// PyPI-vs-conda-forge metadata-skew class, see
    /// `route_metadata_consistent`): the raw conda `depends` array of
    /// the routed build, when the caller has it available. Empty when
    /// unavailable (older probes, most tests) -- the check then simply
    /// has nothing to contradict and the route proceeds unchecked,
    /// identical to pre-this-fix behavior.
    pub depends: Vec<String>,
}

fn active_input_requirement(
    raw: &str,
    target: &uv_pep508::MarkerEnvironment,
) -> Result<Option<(String, String)>> {
    let requirement: Requirement = crate::pep508_lenient::parse_requirement_lenient(raw)
        .with_context(|| format!("parsing authoritative uv input requirement `{raw}`"))?;
    if !requirement.marker.evaluate(target, &[]) {
        return Ok(None);
    }
    let specifiers = match requirement.version_or_url.as_ref() {
        Some(uv_pep508::VersionOrUrl::VersionSpecifier(specifiers)) => specifiers.to_string(),
        None => String::new(),
        // Direct URL/path artifacts are protected roots or pin-only archive
        // records, never index-wheel auto-route candidates.
        Some(uv_pep508::VersionOrUrl::Url(_)) => return Ok(None),
    };
    Ok(Some((
        canonical_conda_name(requirement.name.as_ref()),
        specifiers,
    )))
}

/// `retread-deps-from` exact roots stay exact while uv chooses a compatible
/// prior selection, but the retained constraint is the relaxed lower bound
/// used by restoration and conda emission.
fn relax_deps_from_root_specifiers(specifiers: String) -> String {
    if specifiers.contains(',') {
        return specifiers;
    }
    specifiers
        .strip_prefix("===")
        .or_else(|| specifiers.strip_prefix("=="))
        .map(|version| format!(">={version}"))
        .unwrap_or(specifiers)
}

/// Preserve the effective typed uv inputs that produced a closure.
/// The closure wheel versions are deliberately absent: they are solver output
/// and become restoration preferences, not hard requirements.
///
/// uv override semantics are load-bearing here: an active override replaces
/// ordinary root/transitive requirements for that package, while constraints
/// remain additive. Keeping the semantic role lets the later metadata scan
/// apply the same precedence to newly materialized `Requires-Dist` lines.
fn effective_auto_route_input_requirements(
    req: &UvClosureRequest,
) -> Result<BTreeMap<String, Vec<AutoRouteInputRequirement>>> {
    let target = crate::relax::marker_env_for(&req.conda_subdir, &req.python_version)?;
    let mut requirements: BTreeMap<String, Vec<AutoRouteInputRequirement>> = BTreeMap::new();
    let mut constraints: BTreeMap<String, Vec<AutoRouteInputRequirement>> = BTreeMap::new();
    let mut overrides: BTreeMap<String, Vec<AutoRouteInputRequirement>> = BTreeMap::new();
    let push = |destination: &mut BTreeMap<String, Vec<AutoRouteInputRequirement>>,
                raw: &str,
                source: String,
                provenance: Provenance,
                role: AutoRouteInputRole|
     -> Result<()> {
        let Some((name, specifiers)) = active_input_requirement(raw, &target)? else {
            return Ok(());
        };
        let specifiers = if matches!(&provenance, Provenance::DepsFromRelaxed) {
            relax_deps_from_root_specifiers(specifiers)
        } else {
            specifiers
        };
        let requirement = AutoRouteInputRequirement {
            specifiers,
            source,
            provenance,
            role,
        };
        let entries = destination.entry(name).or_default();
        if !entries.contains(&requirement) {
            entries.push(requirement);
        }
        Ok(())
    };

    for raw in &req.dependencies {
        let provenance = crate::pep508_lenient::parse_requirement_lenient(raw)
            .ok()
            .and_then(|requirement: Requirement| {
                req.dependency_provenance
                    .get(&canonical_conda_name(requirement.name.as_ref()))
            })
            .cloned()
            .unwrap_or(Provenance::UvRoot);
        push(
            &mut requirements,
            raw,
            format!("uv root requirement `{raw}`"),
            provenance,
            AutoRouteInputRole::Requirement,
        )?;
    }
    let effective_constraints = effective_constraints(req);
    for (index, raw) in effective_constraints.constraints.iter().enumerate() {
        if effective_constraints
            .auto_route_constraint_indices
            .contains(&index)
        {
            continue;
        }
        let recorded_provenance = crate::pep508_lenient::parse_requirement_lenient(raw)
            .ok()
            .and_then(|requirement: Requirement| {
                effective_constraints
                    .provenance
                    .get(&canonical_conda_name(requirement.name.as_ref()))
            })
            .filter(|provenance| provenance.constraint == *raw);
        let source = match recorded_provenance {
            Some(provenance) => format!(
                "uv constraint `{raw}` from {} `{}` (conda `{}{}`)",
                provenance.source, provenance.env, provenance.conda_name, provenance.conda_version
            ),
            None => format!("uv constraint `{raw}`"),
        };
        let provenance = recorded_provenance
            .map(|record| record.provenance.clone())
            .unwrap_or(Provenance::UvConstraint);
        push(
            &mut constraints,
            raw,
            source,
            provenance,
            AutoRouteInputRole::Constraint,
        )?;
    }
    for raw in effective_overrides(req) {
        push(
            &mut overrides,
            &raw,
            format!("uv override requirement `{raw}`"),
            Provenance::UvOverride,
            AutoRouteInputRole::Override,
        )?;
    }
    let names: BTreeSet<String> = requirements
        .keys()
        .chain(constraints.keys())
        .chain(overrides.keys())
        .cloned()
        .collect();
    let mut effective = BTreeMap::new();
    for name in names {
        let mut entries = if overrides.contains_key(&name) {
            overrides.remove(&name).unwrap_or_default()
        } else {
            requirements.remove(&name).unwrap_or_default()
        };
        entries.extend(constraints.remove(&name).unwrap_or_default());
        effective.insert(name, entries);
    }
    Ok(effective)
}

fn attach_effective_input_requirements(
    closure: &mut UvClosure,
    req: &UvClosureRequest,
) -> Result<()> {
    if closure.effective_input_requirements.is_none() {
        closure.effective_input_requirements = Some(effective_auto_route_input_requirements(req)?);
    }
    Ok(())
}

fn hydrate_route_input_requirements(routes: &mut [AutoRoutedPackage], closure: &UvClosure) {
    let Some(inputs) = &closure.effective_input_requirements else {
        return;
    };
    for route in routes {
        route.input_requirements = inputs
            .get(&canonical_conda_name(&route.pypi_name))
            .cloned()
            .unwrap_or_default();
    }
}

/// Pure routing sweep over one solved closure: which index wheels can
/// move to the conda side this round?
///
/// A wheel is a CANDIDATE unless it is already excluded
/// (`no_emit_packages`), user-kept (`keep-pypi`), protected (root /
/// built wheel), or routed in a previous round. For each candidate the
/// caller-supplied `probe_hits` map (conda name -> hit, from repodata)
/// decides: present = route it.
pub fn plan_auto_route_round(
    closure: &UvClosure,
    req: &UvClosureRequest,
    opts: &AutoRouteOptions,
    already_routed: &[AutoRoutedPackage],
    probe_hits: &BTreeMap<String, RouteProbeHit>,
) -> Result<Vec<AutoRoutedPackage>> {
    let effective_inputs = match &closure.effective_input_requirements {
        Some(inputs) => inputs.clone(),
        None => effective_auto_route_input_requirements(req)?,
    };
    let excluded: BTreeSet<String> = req
        .no_emit_packages
        .iter()
        .map(|n| canonical_conda_name(n))
        .collect();
    let mut out = Vec::new();
    for wheel in &closure.wheels {
        let name = &wheel.name; // canonical (parse_pylock_closure output)
        if excluded.contains(name)
            || opts.keep_pypi.contains(name)
            || opts.protected.contains(name)
            || already_routed.iter().any(|r| &r.pypi_name == name)
        {
            continue;
        }
        let pypi_key = PypiKey::from_pypi(name);
        let conda_name = match opts.name_map.get(&pypi_key) {
            Some(CondaTarget::Mapped(conda_name)) => conda_name.clone(),
            Some(CondaTarget::Disabled) => continue,
            None => CondaName::new(name.clone()),
        };
        let conda_key = conda_name.key();
        // v4.6 Part A: the routing-policy gate. Under `Minimal`, a
        // non-whitelisted candidate never routes regardless of conda
        // availability -- it ships as a wheel.
        if !route_policy_admits(name, conda_key.as_str(), opts) {
            continue;
        }
        if let Some(hit) = probe_hits.get(conda_name.as_spec()) {
            // Route-time metadata-consistency check (prevention for the
            // PyPI-vs-conda-forge metadata-skew class -- run-15's
            // moviepy==2.2.1/pillow==11.3.0 shape): the routed build's
            // OWN conda `depends` might name a version of something the
            // closure ALREADY locked that its own recipe can't actually
            // accept (conda-forge's repackage metadata lagging the
            // upstream PyPI release). Refuse the route rather than ship
            // a conda run-dep the workspace solve is guaranteed to choke
            // on one iteration later; the package stays on PyPI instead.
            if let Err(reason) = route_metadata_consistent(
                name,
                &wheel.version,
                &hit.depends,
                &closure.pins,
                &opts.abi_anchor_pins,
            ) {
                eprintln!(
                    "retread: route refused for {name}=={} — {reason}",
                    wheel.version
                );
                continue;
            }
            out.push(AutoRoutedPackage {
                pypi_name: name.clone(),
                conda_name: conda_name.as_spec().to_string(),
                pypi_version: wheel.version.clone(),
                conda_version: hit.conda_version.clone(),
                channel: hit.channel.clone(),
                input_requirements: effective_inputs.get(name).cloned().unwrap_or_default(),
                origin: RouteOrigin::Fixpoint,
            });
        }
    }
    Ok(out)
}

/// One-level-deep route-time metadata-consistency check (prevention
/// counterpart to the CLI fallback engine's UN-ROUTE cure): before
/// routing `candidate`==`candidate_version` to conda, walk the conda
/// build's own `depends` array and check each entry naming a package the
/// uv closure ALREADY locked (`locked_versions`, PEP 503-normalized name
/// -> resolved version -- `UvClosure::pins`) against that dep's version
/// spec. A mismatch means the routed build's own recipe metadata
/// contradicts the closure the rest of the workspace already committed
/// to -- almost always a conda-forge repackage whose pinned dependency
/// range lags the upstream PyPI release the wheel closure resolved
/// against (the run-15 shape: conda `moviepy-2.2.1`'s own recipe still
/// says `pillow <11.0`, but PyPI's `moviepy 2.2.1` legally allows
/// `pillow <12`, and the closure already locked `pillow==11.3.0`).
///
/// Deliberately shallow (one level): only `depends`'s own entries are
/// checked, never their OWN transitive dependencies -- a contradiction
/// found only several levels down still reaches the ordinary solve
/// attempt as a ladder conflict, for the CLI's generic-repair UN-ROUTE
/// candidate to cure after the fact (`retread lock`'s fallback engine).
/// Unrecognized dep entries (bad name, unparseable spec, `*`/empty
/// range, or a name the closure never locked at all) are silently
/// skipped rather than treated as a contradiction -- this check only
/// ever REFUSES on a provable mismatch, never on missing information.
pub fn route_metadata_consistent(
    candidate: &str,
    candidate_version: &str,
    depends: &[String],
    locked_versions: &BTreeMap<String, String>,
    abi_anchor_pins: &BTreeMap<String, String>,
) -> std::result::Result<(), String> {
    use rattler_conda_types::{ParseStrictness, Version, VersionSpec};
    use std::str::FromStr;
    let _ = candidate_version;

    for dep in depends {
        let trimmed = dep.trim();
        // Conda dep lines are `name version build` (3 whitespace-separated
        // fields, build optional) -- e.g. `python_abi 3.13.* *_cp313`. A
        // 2-way split leaves the build string glued onto the version
        // (`"3.13.* *_cp313"`), which `VersionSpec::from_str` cannot parse,
        // silently falling through the `let Ok(spec) = ... else { continue }`
        // guard below and disarming this entire check for every anchor that
        // carries a build tag (python_abi always does). Match
        // `split_conda_dep_line`'s (`workspace.rs`) 3-way split so the build
        // field is discarded here too.
        let mut parts = trimmed.splitn(3, char::is_whitespace);
        let Some(raw_name) = parts.next() else {
            continue;
        };
        if raw_name.is_empty() {
            continue;
        }
        let dep_name = canonical_conda_name(raw_name);
        if dep_name == canonical_conda_name(candidate) {
            continue;
        }
        let spec_str = parts.next().unwrap_or("").trim();
        if spec_str.is_empty() || spec_str == "*" {
            continue;
        }
        let Ok(spec) = VersionSpec::from_str(spec_str, ParseStrictness::Lenient) else {
            continue;
        };
        if let Some(locked_version) = locked_versions.get(&dep_name) {
            // The pypi-closure path: the routed build's own recipe range
            // vs. the version the rest of the workspace already locked
            // (the run-15 conda-forge repackage metadata skew).
            let Ok(locked) = Version::from_str(locked_version) else {
                continue;
            };
            if !spec.matches(&locked) {
                return Err(format!(
                    "conda repackage metadata ({dep_name} {spec_str}) contradicts locked closure ({dep_name} {locked_version})"
                ));
            }
            continue;
        }
        // Conda-only ABI anchor (`cuda-version`, `python_abi`, ...) the
        // pypi closure never locks -- previously invisible to this check,
        // so a routed build requiring an anchor version the env can't
        // provide (run 16c: `triton ==3.6.0` needs `cuda-version
        // >=12.9,<13`, workspace pins 12.8) sailed through route-time and
        // only surfaced as an unparseable ladder conflict later. Check the
        // build's requirement against the workspace's concretely pinned
        // anchor instead. Only an EXACT workspace pin arms the check, so it
        // never over-refuses a range the build might legally fall inside.
        //
        // Deliberately keyed by `raw_name`, NOT the PEP503-canonicalized
        // `dep_name`: `ABI_ANCHOR_NAMES` and `abi_anchor_pins` are both
        // populated from raw conda dependency identifiers, which use
        // underscores conda-side names never do (`python_abi`, the
        // `gcc_`/`sysroot_`-prefixed compiler families) -- canonicalizing
        // to `dep_name` turns `python_abi` into `python-abi`, which
        // matches neither `ABI_ANCHOR_NAMES`'s literal entry nor the
        // anchor map's key, silently disarming the check for every
        // underscore-named anchor (run 17's root cause for `python_abi`).
        if crate::solve::is_abi_anchor(raw_name)
            && let Some(anchor_spec) = abi_anchor_pins.get(raw_name)
            && let Some(pinned) = exact_anchor_version(anchor_spec)
            && !spec.matches(&pinned)
        {
            return Err(format!(
                "routed build's conda depend ({dep_name} {spec_str}) contradicts the workspace ABI anchor ({dep_name} {anchor_spec})"
            ));
        }
    }
    Ok(())
}

/// The single exact version an ABI-anchor workspace pin names, if it is
/// an exact pin (`==X`, `=X`, or a bare `X`) -- `None` for ranges,
/// globs, or any inequality operator. Keeps [`route_metadata_consistent`]'s
/// ABI-anchor branch to a PROVABLE contradiction: an exact env pin the
/// routed build's requirement demonstrably excludes, never a range the
/// build might still satisfy.
fn exact_anchor_version(spec: &str) -> Option<rattler_conda_types::Version> {
    use rattler_conda_types::Version;
    use std::str::FromStr;
    let s = spec.trim();
    if s.is_empty() || s == "*" || s.contains(',') {
        return None;
    }
    let v = s
        .strip_prefix("==")
        .or_else(|| s.strip_prefix('='))
        .unwrap_or(s)
        .trim();
    if v.is_empty() || v.contains('*') || v.starts_with(['>', '<', '!', '~', '=']) {
        return None;
    }
    Version::from_str(v).ok()
}

/// The conda names + `==version` specs to probe for one round's
/// candidates (everything [`plan_auto_route_round`] would consider).
/// Returned as (conda_name, spec) pairs, deduped.
pub fn auto_route_probe_specs(
    closure: &UvClosure,
    req: &UvClosureRequest,
    opts: &AutoRouteOptions,
    already_routed: &[AutoRoutedPackage],
) -> Vec<(String, String)> {
    let excluded: BTreeSet<String> = req
        .no_emit_packages
        .iter()
        .map(|n| canonical_conda_name(n))
        .collect();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen: BTreeSet<(PypiKey, String)> = BTreeSet::new();
    for wheel in &closure.wheels {
        let name = &wheel.name;
        if excluded.contains(name)
            || opts.keep_pypi.contains(name)
            || opts.protected.contains(name)
            || already_routed.iter().any(|r| &r.pypi_name == name)
        {
            continue;
        }
        let pypi_key = PypiKey::from_pypi(name);
        let conda_name = match opts.name_map.get(&pypi_key) {
            Some(CondaTarget::Mapped(conda_name)) => conda_name.clone(),
            Some(CondaTarget::Disabled) => continue,
            None => CondaName::new(name.clone()),
        };
        let conda_key = conda_name.key();
        // v4.6 Part A: don't even probe repodata for candidates the
        // routing policy refuses -- they ship as wheels.
        if !route_policy_admits(name, conda_key.as_str(), opts) {
            continue;
        }
        let spec = format!("=={}", wheel.version);
        if seen.insert((conda_key, spec.clone())) {
            out.push((conda_name.as_spec().to_string(), spec));
        }
    }
    out
}

/// Apply one round's routing decisions to the request: each routed
/// package is excluded from the exported closure (`--no-emit-package`)
/// and its resolved version becomes a `constraint-dependencies` pin (so
/// the re-lock cannot drift the rest of the graph away from what conda
/// will provide). Provenance records `source = "auto-route"`.
pub fn apply_auto_route(req: &mut UvClosureRequest, hits: &[AutoRoutedPackage]) {
    for h in hits {
        req.no_emit_packages.push(h.pypi_name.clone());
        let line = format!("{}=={}", h.pypi_name, h.pypi_version);
        let index = req.constraints.constraints.len();
        req.constraints.constraints.push(line.clone());
        req.constraints.auto_route_constraint_indices.insert(index);
        req.constraints
            .provenance
            .entry(h.pypi_name.clone())
            .or_insert_with(|| ConstraintProvenance {
                constraint: line,
                conda_name: h.conda_name.clone(),
                conda_version: format!("=={}", h.conda_version),
                source: "auto-route".to_string(),
                env: "default".to_string(),
                provenance: Provenance::PriorSelection,
            });
    }
}

/// spec-uv-restructure M2 outer loop: solve, sweep the closure for
/// wheels a workspace channel can provide at the resolved version, move
/// them to the conda side, re-solve, repeat to fixpoint (max
/// [`AUTO_ROUTE_MAX_ROUNDS`] discovery rounds — the routing set only
/// grows, so this terminates).
///
/// * `solve`: computes a closure for the (progressively updated)
///   request — production wires [`compute_closure`]; tests can can it.
/// * `probe`: `(conda_name, "==version")` -> conda availability —
///   production wires `crate::probe::find_route`; tests can can it.
///
/// The returned closure's `auto_routed` lists every moved package;
/// each move is logged as `auto-routed X==v to conda (channel C)`.
///
/// Compatibility wrapper over [`auto_route_fixpoint_checked`] with the
/// co-installability check disabled (every routing round is accepted).
pub async fn auto_route_fixpoint<S, P>(
    req: &UvClosureRequest,
    opts: &AutoRouteOptions,
    solve: S,
    probe: P,
) -> Result<UvClosure>
where
    S: FnMut(UvClosureRequest) -> futures::future::BoxFuture<'static, Result<UvClosure>>,
    P: Fn(String, String) -> futures::future::BoxFuture<'static, Option<RouteProbeHit>>,
{
    auto_route_fixpoint_checked(req, opts, solve, probe, |_| {
        Box::pin(async { CoInstallVerdict::Skipped("co-solve not wired".into()) })
    })
    .await
}

/// Verdict of the conda co-installability check over one candidate
/// auto-routed set (exact `conda_name ==conda_version` pins solved
/// together against the workspace channels).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoInstallVerdict {
    /// The pins co-install: accept the round.
    Sat,
    /// The conda solver proved the package set unsatisfiable. This verdict is
    /// monotone: every superset is also unsatisfiable, so delta-debugging may
    /// safely remove a whole block at once.
    Unsat(Vec<String>),
    /// A policy check or solver failure rejected this exact package set
    /// without proving monotone solver unsatisfiability. Exact-unsat sets are
    /// still handled as unsatisfiable by the legacy linear reducer, but must
    /// never authorize block deletion or reason-hint pruning.
    ExactUnsat(Vec<String>),
    /// The check could not run (no repodata on disk, offline, ...).
    /// Routing proceeds UNCHECKED — identical to pre-check behavior —
    /// so a missing cache can never veto a build. Deterministic given
    /// the same cache state.
    Skipped(String),
}

impl CoInstallVerdict {
    fn is_unsat(&self) -> bool {
        matches!(self, Self::Unsat(_) | Self::ExactUnsat(_))
    }

    /// Only solver-proven unsatisfiability is monotone under adding routes.
    /// `ExactUnsat` can be a policy rejection, so it cannot justify skipping
    /// candidate-local recovery probes.
    fn is_monotone_unsat(&self) -> bool {
        matches!(self, Self::Unsat(_))
    }
}

/// One conda route considered for generated run-dependency emission.
///
/// Unlike [`AutoRoutedPackage`], this type also represents dependencies
/// which were already destined for conda before Rule 2 considered moving a
/// PyPI dependency there. `spec` is the version portion of the conda match
/// spec; an empty string and `*` both mean unconstrained.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CondaRouteSpec {
    pub pypi_name: PypiKey,
    pub conda_name: CondaName,
    pub spec: String,
}

impl CondaRouteSpec {
    /// Render this route as a conda match spec suitable for the shared
    /// co-installability oracle.
    pub fn match_spec(&self) -> CondaMatchSpec {
        self.conda_name.match_spec(&self.spec)
    }
}

/// Strict Rule 2 routing outcome. Accepted dependencies may be emitted as
/// conda routes; rejected dependencies must remain on PyPI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JointRouteSelection {
    pub accepted: Vec<CondaRouteSpec>,
    pub rejected: Vec<CondaRouteSpec>,
}

/// Select Rule 2 conda routes only when they co-solve with the dependencies
/// already fixed on the conda side.
///
/// The common case costs one solve over the complete set. If that set is not
/// satisfiable, the fixed baseline must first prove satisfiable; otherwise
/// there is no sound candidate-level decision and `None` is returned. From a
/// satisfiable baseline, deletion-minimal unsatisfiable candidate groups are
/// isolated and rejected together until the remaining set co-solves. This
/// preserves unrelated routes while handling conflicts that cannot be healed
/// by removing only one member. Only a positive [`CoInstallVerdict::Sat`]
/// may move a dependency to conda; skipped probes conservatively keep every
/// unresolved candidate on PyPI.
pub async fn select_jointly_solvable_routes<C, F>(
    fixed: Vec<CondaRouteSpec>,
    candidates: Vec<CondaRouteSpec>,
    co_solve: &C,
) -> Option<JointRouteSelection>
where
    C: Fn(Vec<CondaRouteSpec>) -> F,
    F: std::future::Future<Output = CoInstallVerdict>,
{
    select_jointly_solvable_routes_inner(fixed, candidates, co_solve, 1, CoreReducer::Bisect).await
}

/// Bundle-qualified production entry point. The bundle is intentionally not
/// logged here:
/// [`crate::handler::CondaCoSolveContext`] owns aggregate per-bundle probe
/// accounting across pre-lock, provider, and localization probes.
pub(crate) async fn select_jointly_solvable_routes_for_bundle<C, F>(
    _bundle: &str,
    fixed: Vec<CondaRouteSpec>,
    candidates: Vec<CondaRouteSpec>,
    co_solve: &C,
    parallelism: usize,
) -> Option<JointRouteSelection>
where
    C: Fn(Vec<CondaRouteSpec>) -> F,
    F: std::future::Future<Output = CoInstallVerdict>,
{
    select_jointly_solvable_routes_inner(
        fixed,
        candidates,
        co_solve,
        parallelism.max(1),
        CoreReducer::Bisect,
    )
    .await
}

#[derive(Clone, Copy)]
enum CoreReducer {
    Bisect,
    #[cfg(test)]
    Linear,
}

async fn select_jointly_solvable_routes_inner<C, F>(
    fixed: Vec<CondaRouteSpec>,
    candidates: Vec<CondaRouteSpec>,
    co_solve: &C,
    parallelism: usize,
    reducer: CoreReducer,
) -> Option<JointRouteSelection>
where
    C: Fn(Vec<CondaRouteSpec>) -> F,
    F: std::future::Future<Output = CoInstallVerdict>,
{
    let fixed: Vec<CondaRouteSpec> = fixed
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let candidates: Vec<CondaRouteSpec> = candidates
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    // Retain the first complete-set verdict so an unsatisfiable request is not
    // immediately solved a second time after the fixed-baseline check.
    let mut next_verdict = Some(co_solve(combined_routes(&fixed, &candidates)).await);
    if matches!(next_verdict.as_ref(), Some(CoInstallVerdict::Sat)) {
        return Some(JointRouteSelection {
            accepted: candidates,
            rejected: Vec::new(),
        });
    }

    if !matches!(co_solve(fixed.clone()).await, CoInstallVerdict::Sat) {
        return None;
    }

    let mut rejected = Vec::new();
    let mut remaining = candidates;
    loop {
        let verdict = match next_verdict.take() {
            Some(verdict) => verdict,
            None => co_solve(combined_routes(&fixed, &remaining)).await,
        };
        let use_exact_linear = matches!(&verdict, CoInstallVerdict::ExactUnsat(_));
        match verdict {
            CoInstallVerdict::Sat => {
                return Some(JointRouteSelection {
                    accepted: remaining,
                    rejected,
                });
            }
            CoInstallVerdict::Skipped(_) => {
                rejected.extend(remaining);
                return Some(JointRouteSelection {
                    accepted: Vec::new(),
                    rejected,
                });
            }
            CoInstallVerdict::Unsat(reasons) => {
                // Resolvo normally names a directly conflicting root in its
                // explanation. Prove a small number of those hints against
                // the already-satisfiable fixed baseline before falling back
                // to exhaustive core reduction. A singleton that is UNSAT is
                // itself a deletion-minimal core, so rejecting it cannot
                // change which routes are ultimately eligible. The cap keeps
                // a broad/noisy explanation from adding more work than the
                // fallback it is meant to avoid.
                const SINGLETON_HINT_LIMIT: usize = 8;
                let hinted: Vec<CondaRouteSpec> = remaining
                    .iter()
                    .filter(|candidate| {
                        reasons.iter().any(|reason| {
                            unsat_reason_names_package(reason, candidate.conda_name.as_spec())
                        })
                    })
                    .take(SINGLETON_HINT_LIMIT + 1)
                    .cloned()
                    .collect();
                if !hinted.is_empty() && hinted.len() <= SINGLETON_HINT_LIMIT {
                    use futures::StreamExt;

                    let fixed_for_trials = fixed.as_slice();
                    let co_solve_for_trials = co_solve;
                    let mut singleton_trials =
                        futures::stream::iter(hinted.into_iter().enumerate())
                            .map(move |(index, candidate)| async move {
                                let verdict = co_solve_for_trials(combined_routes(
                                    fixed_for_trials,
                                    std::slice::from_ref(&candidate),
                                ))
                                .await;
                                (index, candidate, verdict)
                            })
                            .buffer_unordered(parallelism)
                            .collect::<Vec<_>>()
                            .await;
                    singleton_trials.sort_by_key(|(index, _, _)| *index);
                    let singleton_cores = singleton_trials
                        .into_iter()
                        .filter_map(|(_, candidate, verdict)| {
                            matches!(verdict, CoInstallVerdict::Unsat(_)).then_some(candidate)
                        })
                        .collect::<Vec<_>>();
                    if !singleton_cores.is_empty() {
                        tracing::info!(
                            routes = ?singleton_cores
                                .iter()
                                .map(|route| route.conda_name.as_spec())
                                .collect::<Vec<_>>(),
                            "joint route solve: rejected unsat-reason singleton cores",
                        );
                        let singleton_set: BTreeSet<_> = singleton_cores.iter().cloned().collect();
                        rejected.extend(singleton_cores);
                        remaining.retain(|route| !singleton_set.contains(route));
                        continue;
                    }
                }
            }
            CoInstallVerdict::ExactUnsat(_) => {}
        }

        let mut core = remaining.clone();
        match (reducer, use_exact_linear) {
            (_, true) => {
                reduce_unsat_core_linear(&fixed, &remaining, &mut core, co_solve, parallelism)
                    .await;
            }
            (CoreReducer::Bisect, false) => {
                reduce_unsat_core_bisect(&fixed, &remaining, &mut core, co_solve, parallelism)
                    .await;
            }
            #[cfg(test)]
            (CoreReducer::Linear, false) => {
                reduce_unsat_core_linear(&fixed, &remaining, &mut core, co_solve, parallelism)
                    .await;
            }
        }

        // A satisfiable fixed baseline makes an empty unsat core impossible,
        // but fail closed if an inconsistent oracle reports one.
        if core.is_empty() {
            rejected.extend(remaining);
            return Some(JointRouteSelection {
                accepted: Vec::new(),
                rejected,
            });
        }
        let core_set: BTreeSet<_> = core.iter().cloned().collect();
        rejected.extend(core);
        remaining.retain(|route| !core_set.contains(route));
    }
}

fn combined_routes(fixed: &[CondaRouteSpec], accepted: &[CondaRouteSpec]) -> Vec<CondaRouteSpec> {
    fixed
        .iter()
        .chain(accepted)
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Ordered block-deletion delta debugging.
///
/// For a block `H`, an UNSAT verdict for `core - H` proves by monotonicity
/// that the legacy left-to-right scan would remove every member of `H`.
/// Otherwise the block is split left then right against the updated core.
/// Residual blocks use the original linear scan verbatim. This preserves the
/// exact deletion-minimal core and rejection order while reducing irrelevant
/// candidate probes from O(N) to O(log N) per small core.
async fn reduce_unsat_core_bisect<C, F>(
    fixed: &[CondaRouteSpec],
    ordered: &[CondaRouteSpec],
    core: &mut Vec<CondaRouteSpec>,
    co_solve: &C,
    parallelism: usize,
) where
    C: Fn(Vec<CondaRouteSpec>) -> F,
    F: std::future::Future<Output = CoInstallVerdict>,
{
    const LINEAR_RESIDUAL: usize = 4;

    if ordered.len() <= LINEAR_RESIDUAL {
        reduce_unsat_core_linear(fixed, ordered, core, co_solve, parallelism).await;
        return;
    }

    // If an exact-only failure appears anywhere in the speculative bisection,
    // discard every bulk mutation and replay the complete legacy scan. This
    // protects byte-for-byte output even for nonmonotone policy oracles.
    let original_core = core.clone();

    // The root complement is the fixed baseline, which the caller already
    // proved SAT. Start with its two children and process left before right.
    let midpoint = ordered.len() / 2;
    let mut pending = vec![(midpoint, ordered.len()), (0, midpoint)];
    let mut bulk_deleted = false;
    while let Some((start, end)) = pending.pop() {
        let active = ordered[start..end]
            .iter()
            .filter(|candidate| core.contains(candidate))
            .cloned()
            .collect::<Vec<_>>();
        if active.is_empty() {
            continue;
        }
        if active.len() <= LINEAR_RESIDUAL {
            // Before any bulk deletion, trials in a dense residual are
            // independent and can use the bounded probe pool. Once a block
            // has been removed, keep the legacy replay probe-minimal: every
            // later trial depends on the updated core.
            let residual_parallelism = if bulk_deleted { 1 } else { parallelism };
            reduce_unsat_core_linear(
                fixed,
                &ordered[start..end],
                core,
                co_solve,
                residual_parallelism,
            )
            .await;
            continue;
        }

        let active: BTreeSet<_> = active.into_iter().collect();
        let trial = core
            .iter()
            .filter(|route| !active.contains(*route))
            .cloned()
            .collect::<Vec<_>>();
        match co_solve(combined_routes(fixed, &trial)).await {
            CoInstallVerdict::Unsat(_) => {
                *core = trial;
                bulk_deleted = true;
                continue;
            }
            CoInstallVerdict::ExactUnsat(_) => {
                *core = original_core;
                reduce_unsat_core_linear(fixed, ordered, core, co_solve, parallelism).await;
                return;
            }
            CoInstallVerdict::Sat | CoInstallVerdict::Skipped(_) => {}
        }

        let midpoint = start + (end - start) / 2;
        pending.push((midpoint, end));
        pending.push((start, midpoint));
    }
}

async fn reduce_unsat_core_linear<C, F>(
    fixed: &[CondaRouteSpec],
    ordered: &[CondaRouteSpec],
    core: &mut Vec<CondaRouteSpec>,
    co_solve: &C,
    parallelism: usize,
) where
    C: Fn(Vec<CondaRouteSpec>) -> F,
    F: std::future::Future<Output = CoInstallVerdict>,
{
    use futures::StreamExt;

    let parallelism = parallelism.max(1);
    let mut cursor = 0usize;
    while cursor < ordered.len() {
        // Every trial in a wave is derived from the same immutable core.
        // Sat/skipped results can be replayed in order. The first unsat
        // commits its trial; every later result is stale and discarded.
        let snapshot = core.clone();
        let mut batch = Vec::with_capacity(parallelism);
        while cursor < ordered.len() && batch.len() < parallelism {
            let index = cursor;
            cursor += 1;
            if snapshot.contains(&ordered[index]) {
                batch.push((index, ordered[index].clone()));
            }
        }
        if batch.is_empty() {
            continue;
        }

        let fixed_for_trials = fixed;
        let snapshot_for_trials = &snapshot;
        let co_solve_for_trials = co_solve;
        let mut trials = futures::stream::iter(batch)
            .map(move |(index, candidate)| async move {
                let mut trial = snapshot_for_trials.clone();
                let pos = trial
                    .iter()
                    .position(|route| route == &candidate)
                    .expect("batched deletion candidate belongs to the core snapshot");
                trial.remove(pos);
                let verdict = co_solve_for_trials(combined_routes(fixed_for_trials, &trial)).await;
                (index, trial, verdict)
            })
            .buffer_unordered(parallelism)
            .collect::<Vec<_>>()
            .await;
        trials.sort_by_key(|(index, _, _)| *index);

        for (index, trial, verdict) in trials {
            if verdict.is_unsat() {
                *core = trial;
                cursor = index + 1;
                break;
            }
        }
    }
}

#[cfg(test)]
pub(crate) async fn select_jointly_solvable_routes_linear_reference<C, F>(
    fixed: Vec<CondaRouteSpec>,
    candidates: Vec<CondaRouteSpec>,
    co_solve: &C,
) -> Option<JointRouteSelection>
where
    C: Fn(Vec<CondaRouteSpec>) -> F,
    F: std::future::Future<Output = CoInstallVerdict>,
{
    select_jointly_solvable_routes_inner(fixed, candidates, co_solve, 1, CoreReducer::Linear).await
}

#[cfg(test)]
pub(crate) async fn select_jointly_solvable_routes_bisect_for_test<C, F>(
    fixed: Vec<CondaRouteSpec>,
    candidates: Vec<CondaRouteSpec>,
    co_solve: &C,
    parallelism: usize,
) -> Option<JointRouteSelection>
where
    C: Fn(Vec<CondaRouteSpec>) -> F,
    F: std::future::Future<Output = CoInstallVerdict>,
{
    select_jointly_solvable_routes_inner(
        fixed,
        candidates,
        co_solve,
        parallelism.max(1),
        CoreReducer::Bisect,
    )
    .await
}

/// Does one resolvo unsat-reason line name this conda package?
///
/// Reasons embed names either as `name ==ver` / `name >=ver` match
/// specs or as `name-version-build` filenames. Plain substring search
/// over-matches (`ray` in `ray-core`, `numpy` in `numpydoc`), so an
/// occurrence only counts when:
///   * the char before it is not part of a conda name
///     (`[a-z0-9._-]`), and
///   * the char after it is either not a name char, or is `-`
///     immediately followed by a digit (the `name-1.2.3-build`
///     filename form; `ray-core` stays rejected).
pub fn unsat_reason_names_package(reason: &str, conda_name: &str) -> bool {
    // `-`/`_`/`.` are equivalent under conda name normalization
    // (typing_extensions vs typing-extensions): fold both sides to `-`
    // before matching. Versions in the reason get mangled by the fold,
    // but only name-occurrence boundaries matter here.
    let fold = |s: &str| s.to_ascii_lowercase().replace(['_', '.'], "-");
    let hay = fold(reason);
    let needle = fold(conda_name);
    if needle.is_empty() {
        return false;
    }
    let is_name_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    let bytes = hay.as_bytes();
    let mut from = 0usize;
    while let Some(pos) = hay[from..].find(&needle) {
        let start = from + pos;
        let end = start + needle.len();
        let before_ok = start == 0 || !is_name_char(hay[..start].chars().next_back().unwrap());
        let after_ok = match hay[end..].chars().next() {
            None => true,
            Some(c) if !is_name_char(c) => true,
            Some('-') => hay[end + 1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit()),
            Some(_) => false,
        };
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
        if from >= bytes.len() {
            break;
        }
    }
    false
}

/// spec-uv-restructure M2 loop with the self-healing un-route step
/// (fix for the exact-pin co-installability blocker): after each round
/// that would GROW the routing set, `co_solve` checks that the whole
/// candidate routed set (exact conda pins) still co-installs on the
/// workspace channels.
///
/// * `Sat` / `Skipped`: the round is applied as before.
/// * `Unsat(reasons)`: every candidate whose conda name appears in the
///   unsat report is UN-ROUTED — moved back into the wheel closure and
///   blocked from all future rounds — then the request is rebuilt from
///   the surviving routes and the closure re-locked. `force-conda`
///   names are exempt (warned, kept routed). If no routed name is
///   named, the report is about something else entirely (channel-side
///   breakage the un-route cannot heal); the round is applied with a
///   warning so the workspace solve surfaces the real error.
///
/// Determinism: the verdict is a pure function of the candidate pin
/// set + the channel repodata snapshot (and `Skipped` degrades to the
/// old unchecked behavior), so identical inputs give identical routing.
/// Termination: growth rounds are capped at [`AUTO_ROUTE_MAX_ROUNDS`];
/// every un-route iteration strictly grows the blocked set, which is
/// bounded by the closure size.
/// Rebuild the closure request from scratch: base request + surviving
/// routes + workspace-harmonized pypi pins (run-34; see
/// [`AutoRouteOptions::workspace_conda_versions`]). Every rebuild site
/// in the fixpoint goes through this so a harmonized pin survives
/// un-route rebuilds and vice versa.
fn rebuild_routed_request(
    base: &UvClosureRequest,
    routed: &[AutoRoutedPackage],
    harmonize_pins: &BTreeMap<String, (String, String)>,
) -> UvClosureRequest {
    let mut req = base.clone();
    apply_auto_route(&mut req, routed);
    for (pypi_name, (version, conda_name)) in harmonize_pins {
        let line = format!("{pypi_name}=={version}");
        req.constraints.constraints.push(line.clone());
        req.constraints.provenance.insert(
            pypi_name.clone(),
            ConstraintProvenance {
                constraint: line,
                conda_name: conda_name.clone(),
                conda_version: format!("=={version}"),
                source: "workspace-harmonize".to_string(),
                env: "default".to_string(),
                provenance: Provenance::WorkspaceCondaFact("default".to_string()),
            },
        );
    }
    req
}

pub async fn auto_route_fixpoint_checked<S, P, C>(
    req: &UvClosureRequest,
    opts: &AutoRouteOptions,
    mut solve: S,
    probe: P,
    co_solve: C,
) -> Result<UvClosure>
where
    S: FnMut(UvClosureRequest) -> futures::future::BoxFuture<'static, Result<UvClosure>>,
    P: Fn(String, String) -> futures::future::BoxFuture<'static, Option<RouteProbeHit>>,
    C: Fn(Vec<AutoRoutedPackage>) -> futures::future::BoxFuture<'static, CoInstallVerdict>,
{
    let base_req = req.clone();
    let mut req = req.clone();
    let mut closure = solve(req.clone()).await?;
    if !opts.enabled {
        return Ok(closure);
    }
    let mut routed: Vec<AutoRoutedPackage> = Vec::new();
    // PyPI names the un-route step moved back to the wheel closure;
    // excluded from every later round exactly like `keep-pypi`.
    let mut blocked: BTreeSet<String> = BTreeSet::new();
    // Workspace-harmonized pins (run-34): pypi_name -> (version, conda
    // name). Applied as uv `constraint-dependencies` on every rebuild so
    // the closure re-locks the package at the version the consuming
    // envs' workspace solve provides (hand-written pins win). Each name
    // is harmonized at most once (`harmonize_tried`); if it is named in
    // an unsat core AGAIN afterwards, the un-route fallback takes over.
    let mut harmonize_pins: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut harmonize_tried: BTreeSet<String> = BTreeSet::new();
    let mut growth_rounds = 0usize;
    // Belt-and-braces bound: growth rounds + one iteration per possible
    // blocked name. The loop provably progresses (each iteration grows
    // `routed`, grows `blocked`, or breaks), so this never fires.
    let hard_cap = AUTO_ROUTE_MAX_ROUNDS + closure.wheels.len() + 8;
    for _iteration in 0..hard_cap {
        // Effective opt-out set for this iteration: user keep-pypi plus
        // everything the self-heal has blocked so far.
        let mut eff_opts = opts.clone();
        eff_opts.keep_pypi.extend(blocked.iter().cloned());
        // Probe every still-unrouted closure wheel's conda equivalent at
        // the resolved version — the WHOLE round's candidate batch runs
        // concurrently (same 16-way bound as `probe_many`; repodata is
        // in-memory-cached after the first hit per (channel, subdir), so
        // this collapses a cold 100-package sweep from serial fetch
        // latency to a handful of parallel fetches). The round loop
        // itself stays serial: each re-lock depends on the previous
        // round's routing set.
        use futures::stream::{self, StreamExt};
        let batch: Vec<(String, Option<RouteProbeHit>)> =
            stream::iter(auto_route_probe_specs(&closure, &req, &eff_opts, &routed))
                .map(|(conda_name, spec)| {
                    let fut = probe(conda_name.clone(), spec);
                    async move { (conda_name, fut.await) }
                })
                .buffer_unordered(AUTO_ROUTE_PROBE_CONCURRENCY)
                .collect()
                .await;
        let mut hits: BTreeMap<String, RouteProbeHit> = BTreeMap::new();
        for (conda_name, hit) in batch {
            if let Some(hit) = hit {
                hits.insert(conda_name, hit);
            }
        }
        let new_routes = plan_auto_route_round(&closure, &req, &eff_opts, &routed, &hits)?;
        if new_routes.is_empty() {
            break; // fixpoint
        }
        // Candidate set = surviving routes + this round's additions;
        // the co-install check always sees the CUMULATIVE pin set (a
        // new pin can conflict with a pin accepted rounds ago).
        let mut candidate = routed.clone();
        candidate.extend(new_routes.iter().cloned());
        let verdict = co_solve(candidate.clone()).await;
        if let CoInstallVerdict::Unsat(reasons) | CoInstallVerdict::ExactUnsat(reasons) = &verdict {
            let mut named: Vec<AutoRoutedPackage> = Vec::new();
            for pkg in &candidate {
                let in_report = reasons
                    .iter()
                    .any(|r| unsat_reason_names_package(r, &pkg.conda_name));
                if !in_report {
                    continue;
                }
                if opts.force_conda.contains(&pkg.pypi_name) {
                    tracing::warn!(
                        bundle = %req.bundle,
                        package = %pkg.pypi_name,
                        "auto-route: {} =={} is named in the conda unsat \
                         report but is force-conda; keeping it routed — \
                         the workspace solve may fail",
                        pkg.conda_name,
                        pkg.conda_version,
                    );
                    continue;
                }
                named.push(pkg.clone());
            }
            if !named.is_empty() {
                // Run-34 doctrine split: a named candidate whose conda
                // name the WORKSPACE solve pins at a different version
                // is HARMONIZED (pypi side re-pinned to the workspace
                // version, closure re-locked, route re-planned at the
                // right version next round) rather than un-routed --
                // un-routing would ship a wheel at the conflicting
                // version that clobbers the conda package the workspace
                // installs (torch 2.10.0 wheel over conda pytorch
                // 2.7.0, pulled by the hand-written pytorch-gpu
                // ==2.7.0). Each name gets ONE harmonization attempt;
                // named again afterwards -> un-route fallback.
                let mut round_harmonized: Vec<String> = Vec::new();
                for pkg in &named {
                    let conda_key = CondaName::new(pkg.conda_name.clone()).key();
                    let ws_version = opts.workspace_conda_versions.get(conda_key.as_str());
                    if let Some(ws_version) = ws_version
                        && ws_version != &pkg.conda_version
                        && !harmonize_tried.contains(&pkg.pypi_name)
                    {
                        harmonize_tried.insert(pkg.pypi_name.clone());
                        harmonize_pins.insert(
                            pkg.pypi_name.clone(),
                            (ws_version.clone(), pkg.conda_name.clone()),
                        );
                        round_harmonized.push(pkg.pypi_name.clone());
                        tracing::info!(
                            bundle = %req.bundle,
                            "auto-route: workspace-harmonized {} {} -> {} \
                             (consuming envs' workspace solve provides conda \
                             {} =={}; hand-written pins win over the uv pick)",
                            pkg.pypi_name,
                            pkg.pypi_version,
                            ws_version,
                            pkg.conda_name,
                            ws_version,
                        );
                        continue;
                    }
                    tracing::info!(
                        bundle = %req.bundle,
                        "auto-route: un-routed {}=={} (conda {} =={}) — \
                         exact conda pins do not co-install; back to the \
                         wheel closure",
                        pkg.pypi_name,
                        pkg.pypi_version,
                        pkg.conda_name,
                        pkg.conda_version,
                    );
                    blocked.insert(pkg.pypi_name.clone());
                }
                let previously_routed = routed.len();
                routed.retain(|r| !blocked.contains(&r.pypi_name));
                if routed.len() != previously_routed || !round_harmonized.is_empty() {
                    // A previously ACCEPTED route was un-routed and/or a
                    // harmonized pin was added: rebuild the request from
                    // scratch (an un-routed exclusion + constraint must
                    // disappear; a harmonized constraint must appear)
                    // and re-lock so wheels rejoin/re-pick accordingly.
                    req = rebuild_routed_request(&base_req, &routed, &harmonize_pins);
                    match solve(req.clone()).await {
                        Ok(c) => closure = c,
                        Err(e) if !round_harmonized.is_empty() => {
                            // The harmonized version has no satisfiable
                            // pypi-side pick (no wheel / metadata refuses
                            // it). Drop THIS round's harmonized pins and
                            // un-route those packages instead -- the
                            // pre-harmonization fallback behavior.
                            tracing::warn!(
                                bundle = %req.bundle,
                                error = %e,
                                "auto-route: workspace-harmonized re-lock \
                                 failed; falling back to un-route for {:?}",
                                round_harmonized,
                            );
                            for name in &round_harmonized {
                                harmonize_pins.remove(name);
                                blocked.insert(name.clone());
                            }
                            routed.retain(|r| !blocked.contains(&r.pypi_name));
                            req = rebuild_routed_request(&base_req, &routed, &harmonize_pins);
                            closure = solve(req.clone()).await?;
                        }
                        Err(e) => return Err(e),
                    }
                }
                // This round's additions were never applied to `req`;
                // re-plan next iteration with the blocked set in force.
                continue;
            }
            // The unsat report names none of the routed candidates
            // directly — the cuda-bindings/cuda-version shape: the
            // solver's phrasing can point at a shared TRANSITIVE
            // anchor (`cuda-version >=13,<14, for which no candidates
            // were found`) rather than the routed package that pulled
            // it in, so text-matching alone finds nothing to blame.
            // Fall back to a greedy retry-solve: drop routed
            // candidates one at a time and re-check; the first
            // single-candidate removal that turns the verdict
            // Sat/Skipped is blamed and un-routed, repeated until
            // fixpoint or the candidate set is exhausted. This is the
            // same co_solve the name-match path already uses — just
            // driven by outcome instead of by string search — so it
            // catches conflicts whose unsat text never mentions an
            // auto-routed name at all.
            let baseline_verdict = co_solve(Vec::new()).await;
            let baseline_unsat = baseline_verdict.is_monotone_unsat();
            let mut greedy: Vec<AutoRoutedPackage> = Vec::new();
            if !baseline_unsat {
                let mut probe_set = candidate.clone();
                loop {
                    // Re-check the CURRENT probe_set before trying another
                    // removal — once it's already Sat/Skipped, stop; a
                    // single-candidate subset of an already-satisfiable set
                    // is not evidence that subset was the offender.
                    if !co_solve(probe_set.clone()).await.is_unsat() {
                        break;
                    }
                    let mut healed_idx: Option<usize> = None;
                    for (i, pkg) in probe_set.iter().enumerate() {
                        if opts.force_conda.contains(&pkg.pypi_name) {
                            continue;
                        }
                        let mut trial = probe_set.clone();
                        trial.remove(i);
                        if !co_solve(trial).await.is_unsat() {
                            healed_idx = Some(i);
                            break;
                        }
                    }
                    let Some(i) = healed_idx else { break };
                    let removed = probe_set.remove(i);
                    tracing::info!(
                        bundle = %req.bundle,
                        "auto-route: greedy retry-solve isolated {}=={} as the \
                         transitive-conflict offender (unsat report named no \
                         auto-routed package directly)",
                        removed.pypi_name,
                        removed.pypi_version,
                    );
                    greedy.push(removed);
                }
            }
            if !greedy.is_empty() {
                for pkg in &greedy {
                    blocked.insert(pkg.pypi_name.clone());
                }
                let previously_routed = routed.len();
                routed.retain(|r| !blocked.contains(&r.pypi_name));
                if routed.len() != previously_routed {
                    req = rebuild_routed_request(&base_req, &routed, &harmonize_pins);
                    closure = solve(req.clone()).await?;
                }
                continue;
            }
            if baseline_unsat {
                tracing::warn!(
                    bundle = %req.bundle,
                    reasons = ?reasons,
                    "auto-route: fixed conda baseline is solver-unsatisfiable; \
                     un-routing cannot heal this — applying the round unchanged",
                );
            } else {
                tracing::warn!(
                    bundle = %req.bundle,
                    reasons = ?reasons,
                    "auto-route: conda co-install check is unsat but names no \
                     auto-routed package and greedy retry-solve found no \
                     single-candidate fix; un-routing cannot heal this — \
                     applying the round unchanged",
                );
            }
        } else if let CoInstallVerdict::Skipped(why) = &verdict {
            tracing::debug!(
                bundle = %req.bundle,
                why = %why,
                "auto-route: co-install check skipped; routing unchecked",
            );
        }
        growth_rounds += 1;
        for h in &new_routes {
            tracing::info!(
                bundle = %req.bundle,
                round = growth_rounds,
                "auto-routed {}=={} to conda (channel {})",
                h.pypi_name,
                h.pypi_version,
                h.channel,
            );
        }
        apply_auto_route(&mut req, &new_routes);
        routed = candidate;
        // Re-lock with the updated exclusions + constraints so transitive
        // deps only the routed wheels pulled in fall out of (or shift
        // within) the closure.
        closure = solve(req.clone()).await?;
        if growth_rounds == AUTO_ROUTE_MAX_ROUNDS {
            tracing::warn!(
                bundle = %req.bundle,
                rounds = AUTO_ROUTE_MAX_ROUNDS,
                "auto-route: reached the round cap before fixpoint; \
                 remaining closure wheels stay on PyPI",
            );
            break;
        }
    }
    closure.auto_routed = routed;
    Ok(closure)
}

// ---------------------------------------------------------------------------
// Self-heal detection: sdist-only + transitive-prerelease closure failures
// ---------------------------------------------------------------------------
//
// Two classes of `uv lock` failure are self-healed by re-solving with a
// pin/route/build rung (see `with_sdist_heal`) instead of surfacing to the
// user:
//
//   * SDIST-ONLY: a transitive dependency publishes NO usable wheel (pure
//     sdist, e.g. `pyperclip`, or a wheel-less version band pinned by a
//     requirer's metadata). Under `--no-build` (spec §8.2 -- retread's
//     source_build path owns builds) uv fails the WHOLE lock loudly, even
//     when the sdist-only package is a deep transitive nobody asked for.
//   * TRANSITIVE PRERELEASE: an exact pre-release pin declared by a
//     TRANSITIVE dependency (e.g. isaacsim-core pinning
//     `tinyobjloader==2.0.0rc13`). uv's `--prerelease
//     if-necessary-or-explicit` only honors a pre-release specifier in a
//     FIRST-PARTY (project) requirement, and "if-necessary" only fires
//     when a package has zero stable releases -- so a transitive exact-rc
//     pin still fails even with the flag set (issue #10, second half).
//
// DETECTION IS STRUCTURED, NOT PROSE-PARSED (issue #10 root cause). The
// old approach regex-matched uv's human-readable stderr for a handful of
// phrasings; any message uv worded differently fell through and failed the
// whole lock. Instead, `compute_closure` runs a SECOND `uv lock` (Pass B)
// with the offending restrictions relaxed (drop `--no-build`, set
// `--prerelease allow`); if Pass B succeeds it EXPORTS the resolved lock
// and reads, from the pylock document itself, exactly which packages
// resolved sdist-only and which resolved to a pre-release version. That
// structured offender set is carried to `with_sdist_heal` as a
// [`HealNeeded`] error, replacing all stderr regex parsing. The manylinux
// platform-tag ceiling stays a DIFFERENT recovery layer's job (glibc
// relaxation, `installer::is_platform_tag_conflict`) and never enters the
// two-pass at all.

/// The two offender classes [`classify_pylock_offenders`] extracts from a
/// Pass-B export.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClosureOffenders {
    /// Packages that resolved WITHOUT a usable wheel (sdist-only):
    /// `(canonical pypi name, resolved version)`.
    pub sdist_only: Vec<(String, String)>,
    /// Packages that resolved to a PEP 440 pre-release version:
    /// `(canonical pypi name, resolved version)`.
    pub prerelease: Vec<(String, String)>,
}

/// Structured outcome of the two-pass detection in [`compute_closure`]:
/// Pass A (`uv lock` with retread's normal restrictions) FAILED, but Pass
/// B (the same lock with the offending restrictions relaxed) SUCCEEDED,
/// and its exported lock was inspected to name the offenders exactly.
/// Carried as an `anyhow` error so [`with_sdist_heal`] can `downcast` it
/// and drive the heal rungs; any OTHER error class (a genuine resolution
/// conflict, a platform-tag ceiling, Pass B also failing) surfaces as an
/// ordinary error and passes straight through the heal wrapper unchanged.
#[derive(Debug, Clone)]
pub struct HealNeeded {
    /// sdist-only offenders. Empty under `sdist-build = "never"` (Pass B
    /// keeps `--no-build`, so sdist-only packages never resolve there --
    /// only the prerelease relaxation applies).
    pub sdist_only: Vec<(String, String)>,
    /// Prerelease offenders. Healed by injecting an explicit first-party
    /// `name==version` pin so uv's `explicit` prerelease policy honors it
    /// on the next Pass A.
    pub prerelease: Vec<(String, String)>,
    /// Pass A's formatted failure, surfaced verbatim if the heal cannot
    /// make progress (never silently drops a dependency).
    pub original_error: String,
}

impl std::fmt::Display for HealNeeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.original_error)
    }
}

impl std::error::Error for HealNeeded {}

/// Classify the offenders in a Pass-B pylock export (structured, no prose
/// parsing). A package is SDIST-ONLY when it carries a source
/// distribution but no wheels in the resolved lock (uv had to build it
/// from source because it publishes no usable wheel); and PRERELEASE when
/// its resolved version parses as a PEP 440 pre-release
/// ([`uv_pep440::Version::any_prerelease`]). Local sources
/// (path/vcs/archive -- retread's own built wheels / editable checkouts)
/// are skipped: they are never index offenders. A package may fall in
/// BOTH lists (a wheel-less pre-release); each list is then handled by its
/// own rung.
pub fn classify_pylock_offenders(pylock_text: &str) -> Result<ClosureOffenders> {
    let doc: toml::Value =
        toml::from_str(pylock_text).context("parsing Pass-B pylock.toml for offender detection")?;
    let packages = doc
        .get("packages")
        .and_then(|p| p.as_array())
        .ok_or_else(|| anyhow!("Pass-B pylock.toml: missing [[packages]] array"))?;
    let mut sdist_only = Vec::new();
    let mut prerelease = Vec::new();
    for pkg in packages {
        let Some(name) = pkg.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        // Local sources are never index offenders.
        if pkg.get("directory").is_some()
            || pkg.get("vcs").is_some()
            || pkg.get("archive").is_some()
        {
            continue;
        }
        let Some(version) = pkg.get("version").and_then(|v| v.as_str()) else {
            continue;
        };
        let canon = canonical_conda_name(name);
        // sdist-only: has a source distribution but no wheels resolved.
        let has_sdist = pkg.get("sdist").is_some();
        let has_wheel = pkg
            .get("wheels")
            .and_then(|w| w.as_array())
            .is_some_and(|a| !a.is_empty());
        if has_sdist && !has_wheel {
            sdist_only.push((canon.clone(), version.to_string()));
        }
        // prerelease: resolved version is a PEP 440 pre-release.
        if uv_pep508::uv_pep440::Version::from_str(version)
            .map(|v| v.any_prerelease())
            .unwrap_or(false)
        {
            prerelease.push((canon, version.to_string()));
        }
    }
    Ok(ClosureOffenders {
        sdist_only,
        prerelease,
    })
}

/// A wheel AUTO-BUILT from a PyPI sdist by the sdist-only self-heal's
/// SECOND rung (ladder: conda-route -> sdist auto-build -> wheel retreat
/// -> error), reached when a package has no wheels at all AND no conda
/// channel carries any version of it. Built through the SAME machinery
/// git-sourced `[retread-wheels]` entries use
/// ([`crate::source_build::build_wheel_from_sdist_url`]), stored
/// content-addressed in the shared wheel store
/// ([`crate::wheel::store_wheel_in_cache`]), and carrying the same
/// provenance shape a legacy gym-class sdist-built wheel gets
/// ([`crate::lock::SdistWheelSource`]) so replay never re-resolves
/// (no-resolve edict).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuiltSdistWheel {
    /// PEP 503-canonical PyPI name.
    pub pypi_name: String,
    /// Resolved version (from the built wheel's METADATA).
    pub version: String,
    /// Standardized wheel filename (basename of `wheel_path`).
    pub filename: String,
    /// On-disk path to the built wheel (already persisted into the
    /// shared wheel store; this is the store-relative materialized
    /// copy, hard-linked/copied wherever the caller needs it).
    pub wheel_path: PathBuf,
    /// sha256 of the built wheel's bytes (from
    /// [`crate::wheel::store_wheel_in_cache`]).
    pub sha256: String,
    /// Sdist provenance: index, name, version, and the exact resolved
    /// sdist URL (+ `#sha256` when the index advertised one).
    ///
    /// `None` when the heal did NOT build anything: the index chain already
    /// published a wheel for this exact `name==version` that satisfies the
    /// artifact target's compatibility contract, so that wheel was fetched
    /// and stored instead (p6s wheel-before-build rung). Recording an
    /// `sdist_source` for such an artifact would put a `.tar.gz` URL in the
    /// lock for bytes that were never built from one.
    pub sdist_source: Option<crate::lock::SdistWheelSource>,
}

/// A transitive PRERELEASE pin the heal injected: the offending package
/// resolved to a pre-release version only once uv's prerelease policy was
/// relaxed (Pass B), so the heal re-pins it as an EXPLICIT first-party
/// `name==version` requirement (`req.explicit_pins`) to make uv's
/// `explicit` policy honor it on the next Pass A. Unlike a sdist build,
/// the package keeps its own index wheel; this record exists so the caller
/// can log/audit the repair with the same provenance conventions the
/// route/build rungs use (the resolved version also lands in the closure's
/// `pins` naturally, keeping the repair out of the user's manifest).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrereleasePin {
    /// PEP 503-canonical PyPI name.
    pub pypi_name: String,
    /// Resolved pre-release version pinned explicitly.
    pub version: String,
}

/// Guidance appended to the ORIGINAL uv error when the sdist auto-build
/// rung was attempted for one or more sdist-only names and FAILED for
/// at least one of them. Surfaces the tail of each build failure
/// (already includes the underlying `uv build --wheel` stderr snippet
/// via [`crate::source_build::build_wheel_from_sdist_url`]'s error
/// chain) so the user can act without re-running with more verbosity.
pub fn sdist_build_failed_message(failures: &[(String, String)]) -> String {
    let mut out = String::from("\nsdist auto-build failed for:\n");
    for (name, err) in failures {
        let lines: Vec<&str> = err.lines().collect();
        let tail_start = lines.len().saturating_sub(20);
        out.push_str(&format!("  {name}:\n"));
        for line in &lines[tail_start..] {
            out.push_str("    ");
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str(
        "options: fix the sdist build (missing build backend / native \
         toolchain), allow a manual build (no-build = false), drop-dep, \
         or vendor a wheel.\n",
    );
    out
}

/// Wrap a `solve` closure with the self-heal ladder. On a
/// [`HealNeeded`] error (Pass A failed, Pass B succeeded, offenders named
/// structurally by [`classify_pylock_offenders`]), each offender is
/// repaired before the caller ever sees an error:
///
/// SDIST-ONLY offenders `(name, resolved_version)` climb the pre-existing
/// rungs, now keyed on the EXACT version Pass B resolved (`==version`)
/// rather than a regex-guessed range:
/// 1. **conda-route**: probed against the workspace conda channels at the
///    resolved version (`sdist_probe`). A hit routes the package to conda
///    (exclude from the closure at export + pin). This alone can never
///    satisfy `uv lock` (`--no-emit-package` is export-only), so it runs
///    ALONGSIDE rung 2, never instead of it.
/// 2. **sdist auto-build**: builds the package from its PyPI sdist at the
///    resolved version via `sdist_build` (config `sdist-build = "auto"`,
///    the default). Registers a `tool.uv.sources` path source so the
///    re-solve is satisfied like a real index wheel, and records a
///    [`BuiltSdistWheel`] for the caller to splice into the closure.
/// 3. **wheel retreat**: the build FAILED. Pass B drops `--no-build`, so
///    it is free to drift a package UP onto a release that publishes no
///    wheel at all (mujoco 3.12.0 ships only a tar.gz and its build needs
///    `MUJOCO_PATH`), even though Pass A had happily resolved the newest
///    WHEELED release (3.11.0). A build failure is therefore the signal
///    that this offender is a drift artifact, not a genuine sdist-only
///    package -- genuinely sdist-only names (pyperclip, antlr4) BUILD, so
///    they never reach this rung. Inject a `name<version` cap into
///    `req.constraints` and re-solve, retreating the closure to the newest
///    wheeled release. Bounded by [`SDIST_HEAL_MAX_CAPS`] caps per bundle.
/// 4. **error**: build rung disabled (`sdist_build` is `None`), the same
///    version comes back with its cap already in force, or the cap bound
///    is exhausted -> Pass A's original error surfaces (with the build
///    failure's log tail on a build failure). Never silently drops a
///    dependency. (Under `sdist-build = "never"`, Pass B keeps
///    `--no-build` so sdist-only offenders never appear here in the first
///    place -- this branch is defensive.)
///
/// PRERELEASE offenders `(name, resolved_version)` are re-pinned as an
/// EXPLICIT first-party `name==version` requirement (`req.explicit_pins`
/// -> the synthesized project's `dependencies`), so uv's
/// `if-necessary-or-explicit` policy honors the transitive pre-release on
/// the next Pass A. This is orthogonal to the build policy and works even
/// under `sdist-build = "never"`.
///
/// Bounded by [`AUTO_ROUTE_MAX_ROUNDS`] heal attempts; every attempt that
/// doesn't abort or succeed strictly grows the accumulated
/// routed+built+prereleased set. The routes/builds/prerelease pins
/// discovered are appended to `routed` / `built` / `prereleased` (shared
/// with the caller via `Arc<Mutex<_>>`) so a wrapping caller can splice
/// them into the final closure and log them.
/// Maximum sdist-build RETREAT caps the heal may inject for one bundle
/// (see [`with_sdist_heal`] rung 3). Each cap walks one package down to
/// its previous release; a bundle that needs more than this is drifting,
/// not healing, and the error names every cap attempted.
pub const SDIST_HEAL_MAX_CAPS: usize = 4;

/// `ConstraintProvenance::source` for a retreat cap the sdist heal
/// injected. Never a workspace/user fact: solver bookkeeping only.
pub const SDIST_HEAL_CAP_SOURCE: &str = "sdist-heal-cap";

/// Inject `name<version` retreat caps into the request's constraints
/// (idempotent). Marked as auto-route-class bookkeeping so the cap is
/// never mistaken for an authoritative workspace requirement.
fn apply_heal_caps(req: &mut UvClosureRequest, caps: &[(String, String)]) {
    for (name, version) in caps {
        let line = format!("{name}<{version}");
        if req.constraints.constraints.contains(&line) {
            continue;
        }
        let index = req.constraints.constraints.len();
        req.constraints.constraints.push(line.clone());
        req.constraints.auto_route_constraint_indices.insert(index);
        req.constraints.provenance.insert(
            name.clone(),
            ConstraintProvenance {
                constraint: line,
                conda_name: name.clone(),
                conda_version: format!("<{version}"),
                source: SDIST_HEAL_CAP_SOURCE.to_string(),
                env: "default".to_string(),
                provenance: Provenance::PriorSelection,
            },
        );
    }
}

pub fn with_sdist_heal<S, SP, SB>(
    bundle: String,
    solve: S,
    sdist_probe: SP,
    sdist_build: Option<SB>,
    routed: std::sync::Arc<std::sync::Mutex<Vec<AutoRoutedPackage>>>,
    built: std::sync::Arc<std::sync::Mutex<Vec<BuiltSdistWheel>>>,
    prereleased: std::sync::Arc<std::sync::Mutex<Vec<PrereleasePin>>>,
) -> impl FnMut(UvClosureRequest) -> futures::future::BoxFuture<'static, Result<UvClosure>>
where
    S: FnMut(UvClosureRequest) -> futures::future::BoxFuture<'static, Result<UvClosure>>
        + Send
        + 'static,
    SP: Fn(String, String) -> futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        + Send
        + Sync
        + 'static,
    SB: Fn(String, Option<String>) -> futures::future::BoxFuture<'static, Result<BuiltSdistWheel>>
        + Send
        + Sync
        + 'static,
{
    // `solve` is FnMut: shared across retries WITHIN one call and across
    // the outer fixpoint's repeated calls to this wrapper via a mutex
    // rather than by-value capture (moving it into the `async move` block
    // below would strand the next outer invocation with nothing to call).
    let solve = std::sync::Arc::new(std::sync::Mutex::new(solve));
    let sdist_probe = std::sync::Arc::new(sdist_probe);
    let sdist_build = std::sync::Arc::new(sdist_build);
    // Retreat caps (rung 3) survive the OUTER fixpoint's rounds the same
    // way routes/builds do: the fixpoint owns `req` and knows nothing
    // about them, so they are re-applied to every incoming request.
    let heal_caps: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    move |mut req: UvClosureRequest| {
        let bundle = bundle.clone();
        let solve = std::sync::Arc::clone(&solve);
        let sdist_probe = std::sync::Arc::clone(&sdist_probe);
        let sdist_build = std::sync::Arc::clone(&sdist_build);
        let heal_caps = std::sync::Arc::clone(&heal_caps);
        let routed = std::sync::Arc::clone(&routed);
        let built = std::sync::Arc::clone(&built);
        let prereleased = std::sync::Arc::clone(&prereleased);
        // Already-healed exclusions/pins/path-sources/prerelease-pins
        // accumulated across earlier outer-loop rounds must apply to THIS
        // round's request too — the outer fixpoint owns `req` and knows
        // nothing about them.
        {
            let already = routed.lock().unwrap();
            apply_auto_route(&mut req, &already);
        }
        {
            let already = built.lock().unwrap();
            for w in already.iter() {
                req.built_wheel_sources
                    .insert(w.pypi_name.clone(), w.wheel_path.clone());
                // A path source only applies to FIRST-PARTY requirements
                // (see `UvClosureRequest::explicit_pins`): without this
                // pin a wheel built for a transitive dep is invisible to
                // the resolver and the relock re-fails identically.
                req.explicit_pins
                    .insert(w.pypi_name.clone(), w.version.clone());
            }
        }
        {
            let already = prereleased.lock().unwrap();
            for p in already.iter() {
                req.explicit_pins
                    .insert(p.pypi_name.clone(), p.version.clone());
            }
        }
        {
            let already = heal_caps.lock().unwrap();
            apply_heal_caps(&mut req, &already);
        }
        let fut = (*solve.lock().unwrap())(req.clone());
        Box::pin(async move {
            let mut req = req;
            let mut attempt = fut;
            for _ in 0..AUTO_ROUTE_MAX_ROUNDS {
                match attempt.await {
                    Ok(mut closure) => {
                        attach_effective_input_requirements(&mut closure, &req)?;
                        let mut route_facts = routed.lock().unwrap();
                        hydrate_route_input_requirements(&mut route_facts, &closure);
                        return Ok(closure);
                    }
                    Err(e) => {
                        // ONLY the structured two-pass verdict drives the
                        // heal; every other error class (genuine conflict,
                        // platform-tag ceiling, Pass B also failing) passes
                        // straight through unchanged.
                        let heal = match e.downcast::<HealNeeded>() {
                            Ok(h) => h,
                            Err(other) => return Err(other),
                        };
                        // Name -> version maps (not name sets): whether a
                        // ledger entry EXHAUSTS an offender depends on the
                        // version. A ledger fact at the SAME version the
                        // solve just failed with is genuinely exhausted
                        // (rebuilding the identical wheel can't help). A
                        // ledger fact at a DIFFERENT version is STALE state
                        // -- e.g. persisted facts pin bar==1.5 while the
                        // graph now needs bar==2.5 -- and must be dropped
                        // and re-healed fresh, never used to suppress the
                        // repair (B1 wedge: the old name-set filter emptied
                        // the rebuild set, surfaced Pass A's error forever,
                        // and the failed solve never rewrote the poisoned
                        // facts file).
                        let already_built: std::collections::BTreeMap<String, String> = {
                            let b = built.lock().unwrap();
                            b.iter()
                                .map(|w| (w.pypi_name.clone(), w.version.clone()))
                                .collect()
                        };
                        let already_routed: std::collections::BTreeSet<String> = {
                            let r = routed.lock().unwrap();
                            r.iter().map(|r| r.pypi_name.clone()).collect()
                        };
                        let already_pre: std::collections::BTreeMap<String, String> = {
                            let p = prereleased.lock().unwrap();
                            p.iter()
                                .map(|p| (p.pypi_name.clone(), p.version.clone()))
                                .collect()
                        };
                        // Prerelease offenders not yet pinned at THIS version.
                        let new_pre: Vec<PrereleasePin> = heal
                            .prerelease
                            .iter()
                            .filter(|(n, v)| already_pre.get(n) != Some(v))
                            .map(|(n, v)| PrereleasePin {
                                pypi_name: n.clone(),
                                version: v.clone(),
                            })
                            .collect();
                        // Sdist-only offenders that still need a wheel at
                        // the version Pass B resolved. A name is fully
                        // exhausted only once rung 2 has actually BUILT a
                        // wheel for it AT THAT VERSION (a rung-1 route
                        // alone can never satisfy `uv lock` -- deps-from
                        // proof run 6).
                        let sdist_names: Vec<(String, String)> = heal
                            .sdist_only
                            .iter()
                            .filter(|(n, v)| already_built.get(n) != Some(v))
                            .cloned()
                            .collect();
                        if new_pre.is_empty() && sdist_names.is_empty() {
                            // Nothing new to try -> surface Pass A's error.
                            return Err(anyhow!("{}", heal.original_error));
                        }
                        // Drop stale ledger/request state for anything being
                        // re-healed at a new version, so the fresh fact
                        // replaces (never coexists with) the old one.
                        {
                            let stale_built: Vec<&String> = sdist_names
                                .iter()
                                .map(|(n, _)| n)
                                .filter(|n| already_built.contains_key(*n))
                                .collect();
                            if !stale_built.is_empty() {
                                let mut b = built.lock().unwrap();
                                b.retain(|w| !stale_built.contains(&&w.pypi_name));
                                for n in &stale_built {
                                    req.built_wheel_sources.remove(*n);
                                    req.explicit_pins.remove(*n);
                                    tracing::info!(
                                        bundle = %bundle,
                                        pkg = %n,
                                        "stale persisted built-wheel fact dropped; re-healing fresh",
                                    );
                                }
                            }
                            let stale_pre: Vec<&String> = new_pre
                                .iter()
                                .map(|p| &p.pypi_name)
                                .filter(|n| already_pre.contains_key(*n))
                                .collect();
                            if !stale_pre.is_empty() {
                                let mut p = prereleased.lock().unwrap();
                                p.retain(|e| !stale_pre.contains(&&e.pypi_name));
                                for n in &stale_pre {
                                    req.explicit_pins.remove(*n);
                                }
                            }
                        }

                        // -- sdist rungs (only when a wheel is needed) --
                        let mut new_routes = Vec::new();
                        let mut new_built = Vec::new();
                        if !sdist_names.is_empty() {
                            let Some(build) = sdist_build.as_ref() else {
                                // `sdist-build = "never"`: no wheel can be
                                // produced (should be unreachable -- Pass B
                                // keeps `--no-build` under Never so sdist-
                                // only offenders don't resolve there).
                                return Err(anyhow!("{}", heal.original_error));
                            };
                            let mut build_failures: Vec<(String, String)> = Vec::new();
                            for (name, version) in &sdist_names {
                                let spec = format!("=={version}");
                                // Rung 1: conda-route (skip already-routed).
                                if !already_routed.contains(name)
                                    && let Some(hit) = sdist_probe(name.clone(), spec.clone()).await
                                {
                                    new_routes.push(AutoRoutedPackage {
                                        pypi_name: name.clone(),
                                        conda_name: name.clone(),
                                        pypi_version: version.clone(),
                                        conda_version: hit.conda_version.clone(),
                                        channel: hit.channel.clone(),
                                        input_requirements: Vec::new(),
                                        origin: RouteOrigin::SdistHeal,
                                    });
                                }
                                // Rung 2: build from the sdist at the exact
                                // resolved version.
                                match build(name.clone(), Some(spec)).await {
                                    Ok(w) => new_built.push(w),
                                    Err(be) => {
                                        // N27-RETREAD-173, AND IT IS THE WHOLE
                                        // POINT OF THAT ROW. Rung 3 below reads
                                        // every entry of `build_failures` as
                                        // "Pass B drifted this name UP onto a
                                        // wheel-less release" and caps the name
                                        // — its own comment says "Genuine
                                        // sdist-only packages BUILD, so they
                                        // never reach here". A hermetic
                                        // toolchain that could not be
                                        // provisioned makes EVERY sdist
                                        // unbuildable, so every one of them
                                        // reaches here and the assumption is
                                        // false. That is how a store root
                                        // rattler-build panics on became
                                        // `capping pyperclip<1.8.0 and
                                        // re-solving` and then an
                                        // `isaacsim-core==5.1.0.0 ...
                                        // unsatisfiable` for the operator: a
                                        // filesystem fact delivered as a
                                        // lockfile fact. An environmental
                                        // failure has no retreat to find, so it
                                        // ends the heal loop by NAME instead of
                                        // being healed by a cap that cannot
                                        // work.
                                        // ---- LENGTH-1 NOCAP BEGIN ----
                                        let verdict = crate::hermetic_build::provision_failure(
                                            &be,
                                        )
                                        .map(|failure| failure.to_string());
                                        if let Some(verdict) = verdict {
                                            return Err(be.context(format!(
                                                "the hermetic build toolchain could not be \
                                                 provisioned, so NO sdist in bundle `{bundle}` \
                                                 can be built and `{name}=={version}` is not a \
                                                 dependency conflict; refusing to cap it. \
                                                 {verdict}"
                                            )));
                                        }
                                        // ---- LENGTH-1 NOCAP END ----
                                        build_failures.push((name.clone(), format!("{be:#}")))
                                    }
                                }
                            }
                            // Rung 3: a build failure means Pass B drifted
                            // this name UP onto a wheel-less release (Pass A
                            // resolved the newest WHEELED one under
                            // `--no-build`). Cap it below the failing version
                            // and re-solve so the closure retreats to that
                            // wheeled release. Genuine sdist-only packages
                            // BUILD, so they never reach here.
                            if !build_failures.is_empty() {
                                let mut caps = heal_caps.lock().unwrap();
                                let mut fresh: Vec<(String, String, String)> = Vec::new();
                                for (name, err) in &build_failures {
                                    let Some((_, version)) =
                                        sdist_names.iter().find(|(n, _)| n == name)
                                    else {
                                        continue;
                                    };
                                    // Same version back WITH its cap already
                                    // in force: no retreat left (rung 4).
                                    if caps.iter().any(|(n, v)| n == name && v == version) {
                                        continue;
                                    }
                                    fresh.push((
                                        name.clone(),
                                        version.clone(),
                                        err.lines()
                                            .next()
                                            .unwrap_or("build failed")
                                            .trim()
                                            .to_string(),
                                    ));
                                }
                                if fresh.is_empty() {
                                    bail!(
                                        "{}{}",
                                        heal.original_error,
                                        sdist_build_failed_message(&build_failures)
                                    );
                                }
                                if caps.len() + fresh.len() > SDIST_HEAL_MAX_CAPS {
                                    let attempts: Vec<String> = caps
                                        .iter()
                                        .map(|(n, v)| format!("{n}<{v}"))
                                        .chain(fresh.iter().map(|(n, v, _)| format!("{n}<{v}")))
                                        .collect();
                                    bail!(
                                        "sdist-build retreat exceeded {} caps for bundle `{}` \
                                         (attempted: {}){}",
                                        SDIST_HEAL_MAX_CAPS,
                                        bundle,
                                        attempts.join(", "),
                                        sdist_build_failed_message(&build_failures),
                                    );
                                }
                                for (name, version, first) in &fresh {
                                    tracing::warn!(
                                        bundle = %bundle,
                                        "sdist build for {name}=={version} failed ({first}); \
                                         capping {name}<{version} and re-solving",
                                    );
                                    caps.push((name.clone(), version.clone()));
                                }
                                apply_heal_caps(&mut req, &caps);
                            }
                        }

                        // -- apply discoveries to the request + ledgers --
                        for h in &new_routes {
                            tracing::info!(
                                bundle = %bundle,
                                "sdist-only {} routed to conda (channel {})",
                                h.pypi_name,
                                h.channel,
                            );
                        }
                        apply_auto_route(&mut req, &new_routes);
                        routed.lock().unwrap().extend(new_routes.clone());
                        for w in &new_built {
                            req.built_wheel_sources
                                .insert(w.pypi_name.clone(), w.wheel_path.clone());
                            // First-party pin so the path source applies to
                            // a TRANSITIVE dependency (see the reapply
                            // block above / `explicit_pins` docs).
                            req.explicit_pins
                                .insert(w.pypi_name.clone(), w.version.clone());
                        }
                        built.lock().unwrap().extend(new_built.clone());
                        for p in &new_pre {
                            tracing::info!(
                                bundle = %bundle,
                                "transitive prerelease {}=={} pinned as an explicit \
                                 first-party requirement so uv honors it",
                                p.pypi_name,
                                p.version,
                            );
                            req.explicit_pins
                                .insert(p.pypi_name.clone(), p.version.clone());
                        }
                        prereleased.lock().unwrap().extend(new_pre.clone());

                        attempt = (*solve.lock().unwrap())(req.clone());
                    }
                }
            }
            bail!(
                "self-heal exceeded {} rounds for bundle `{}`",
                AUTO_ROUTE_MAX_ROUNDS,
                bundle,
            );
        })
    }
}

/// Compatibility entry point: [`auto_route_fixpoint`] with the
/// sdist-only self-heal ladder layered underneath (see
/// [`with_sdist_heal`]). `sdist_probe` answers "does ANY workspace
/// conda channel carry `conda_name` at a version matching the given
/// spec?" — production wires [`crate::probe::find_route`] with the
/// spec [`with_sdist_heal`] derives from the originating pypi
/// requirement (falling back to `"*"`, any version, when none can be
/// extracted). `sdist_build` is `Some`
/// when the pack's `sdist-build` config is `"auto"` (default); `None`
/// disables the build rung (`"never"`), reproducing the original
/// conda-route-or-error behavior exactly.
///
/// The routes/built wheels the heal discovers are appended to the
/// returned closure's `auto_routed` list and `wheels` (as `Origin::Built`
/// entries carrying `sdist_source` provenance) respectively — same
/// shape/logging convention as ordinary auto-route hits — even though
/// the outer fixpoint never saw them directly.
pub async fn auto_route_fixpoint_with_sdist_heal<S, P, SP, SB>(
    req: &UvClosureRequest,
    opts: &AutoRouteOptions,
    solve: S,
    probe: P,
    sdist_probe: SP,
    sdist_build: Option<SB>,
) -> Result<UvClosure>
where
    S: FnMut(UvClosureRequest) -> futures::future::BoxFuture<'static, Result<UvClosure>>
        + Send
        + 'static,
    P: Fn(String, String) -> futures::future::BoxFuture<'static, Option<RouteProbeHit>>,
    SP: Fn(String, String) -> futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        + Send
        + Sync
        + 'static,
    SB: Fn(String, Option<String>) -> futures::future::BoxFuture<'static, Result<BuiltSdistWheel>>
        + Send
        + Sync
        + 'static,
{
    let sdist_routed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sdist_built = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    // Prerelease pins the heal injects surface naturally in the closure's
    // `pins`/`wheels` (the offending package keeps its own index wheel); we
    // collect them here only to log/audit the repair.
    let sdist_prereleased = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let healed_solve = with_sdist_heal(
        req.bundle.clone(),
        solve,
        sdist_probe,
        sdist_build,
        std::sync::Arc::clone(&sdist_routed),
        std::sync::Arc::clone(&sdist_built),
        std::sync::Arc::clone(&sdist_prereleased),
    );
    let mut closure = auto_route_fixpoint(req, opts, healed_solve, probe).await?;
    let extra = sdist_routed.lock().unwrap();
    closure.auto_routed.extend(extra.iter().cloned());
    drop(extra);
    let built = sdist_built.lock().unwrap();
    for w in built.iter() {
        closure
            .pins
            .entry(w.pypi_name.clone())
            .or_insert_with(|| w.version.clone());
        closure.wheels.push(LockWheel {
            name: w.pypi_name.clone(),
            version: w.version.clone(),
            origin: Origin::Built,
            filename: w.filename.clone(),
            url: None,
            sha256: Some(w.sha256.clone()),
            requires_dist: Vec::new(),
            // No fetchable index URL: the wheel exists only in the
            // shared wheel store, exactly like a git-source-built wheel
            // (see `crate::lock::LockWheel::must_ship` docs).
            must_ship: true,
            upstream_url: None,
            git_source: None,
            sdist_source: w.sdist_source.clone(),
        });
    }
    Ok(closure)
}

// ---------------------------------------------------------------------------
// Constraint generation (conda pins -> PEP 440), with provenance
// ---------------------------------------------------------------------------

/// Translate a conda version spec into a PEP 440 specifier where
/// representable. Returns `None` for specs that must be skipped (same
/// spirit as `installer::conda_deps_to_constraints` skip rules): `*`,
/// build-string / space-bearing specs, `|` alternations.
pub fn conda_spec_to_pep440(spec: &str) -> Option<String> {
    let s = spec.trim();
    if s.is_empty() || s == "*" || s == "==*" {
        return None;
    }
    // Build strings ("2.1.0 py312_0"), alternations ("1.2|1.3") and
    // anything with characters outside a conservative PEP 440 alphabet
    // are conda-only: skip.
    if s.contains(' ') || s.contains('|') {
        return None;
    }
    let ok = |c: char| c.is_ascii_alphanumeric() || ".*,<>=!~+-".contains(c);
    if !s.chars().all(ok) {
        return None;
    }
    // Operator-prefixed conda specs are PEP 440-compatible as-is
    // (">=1.2,<2", "==1.2.3", "~=1.2", "!=1.3").
    if s.starts_with("==")
        || s.starts_with(">=")
        || s.starts_with("<=")
        || s.starts_with("!=")
        || s.starts_with("~=")
        || s.starts_with('>')
        || s.starts_with('<')
    {
        return Some(s.to_string());
    }
    // conda `=1.2` means 1.2.* (fuzzy).
    if let Some(rest) = s.strip_prefix('=') {
        if rest.is_empty() {
            return None;
        }
        return Some(if rest.ends_with('*') {
            format!("=={rest}")
        } else {
            format!("=={rest}.*")
        });
    }
    // Bare versions: conda treats "1.2" as fuzzy (startswith) and
    // "1.2.*" explicitly so. Both map to `==X.Y.*`.
    if s.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return Some(if s.ends_with('*') {
            format!("=={s}")
        } else {
            format!("=={s}.*")
        });
    }
    None
}

/// `(major, minor)` of a python version string (`"3.11.14"`, `"3.8"`, `"3.8.*"`).
/// `None` when the leading two components are not both plain integers.
fn python_minor(version: &str) -> Option<(u64, u64)> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// Conda names never emitted as PyPI constraints (conda-only surface).
fn is_conda_only_name(name: &str) -> bool {
    name.is_empty() || name == "python" || name == "python_abi" || name.starts_with("__")
}

/// Build the `constraint-dependencies` set from conda pins.
///
/// * `conda_deps`: conda package name -> conda version spec (from the
///   workspace manifest's effective deps or from a `pixi.lock` read).
/// * `name_map`: the *effective* pypi -> conda name map (user
///   `retread-name-map` + fallback table + parselmouth merge). It is
///   inverted here to recover the PyPI name for each conda pin; conda
///   names without a mapping use their PEP 503-canonical form as the
///   PyPI name (identity mapping).
/// * `source` / `env`: recorded verbatim into provenance.
pub fn build_constraints(
    conda_deps: &BTreeMap<String, String>,
    name_map: &NameMap,
    global_name_map: &crate::handler::PypiToCondaMap,
    source: &str,
    env: &str,
) -> ConstraintSet {
    // Invert pypi->conda. BTreeMap iteration is ordered, so on conda-name
    // collisions the alphabetically-first PyPI name wins deterministically.
    // The pack's own `retread-name-map` is inverted FIRST (its edges win);
    // the parselmouth-backed global map (run-38 fix) fills the rest so a
    // hand-written accelerator meta-package pin (`pytorch-gpu ==2.7.0`)
    // maps to the pypi name uv actually resolves (`torch`) even when the
    // pack declares no name map of its own -- previously such a pin
    // produced an inert constraint on a nonexistent pypi name
    // (`pytorch-gpu==2.7.0`) and uv free-picked torch 2.10.
    let mut conda_to_pypi: BTreeMap<PypiKey, PypiKey> = BTreeMap::new();
    for (pypi, target) in name_map {
        let Some(conda) = target.mapped_name() else {
            continue;
        };
        conda_to_pypi
            .entry(conda.key())
            .or_insert_with(|| pypi.clone());
    }
    // Deterministic order: sort the HashMap's pypi keys before merging.
    let mut global_sorted: Vec<(&String, &Vec<String>)> = global_name_map.iter().collect();
    global_sorted.sort_by_key(|(pypi, _)| (*pypi).clone());
    for (pypi, condas) in global_sorted {
        for conda in condas {
            conda_to_pypi
                .entry(CondaName::new(conda.clone()).key())
                .or_insert_with(|| PypiKey::from_pypi(pypi));
        }
    }

    let mut set = ConstraintSet::default();
    for (conda_name, conda_spec) in conda_deps {
        if is_conda_only_name(conda_name) {
            continue;
        }
        let Some(pep) = conda_spec_to_pep440(conda_spec) else {
            continue;
        };
        let conda_key = CondaName::new(conda_name.clone()).key();
        let pypi_name = conda_to_pypi.get(&conda_key).cloned().unwrap_or(conda_key);
        let line = format!("{}{pep}", pypi_name.as_str());
        set.constraints.push(line.clone());
        set.provenance.insert(
            pypi_name.into_string(),
            ConstraintProvenance {
                constraint: line,
                conda_name: conda_name.clone(),
                conda_version: conda_spec.clone(),
                source: source.to_string(),
                env: env.to_string(),
                provenance: Provenance::UvConstraint,
            },
        );
    }
    set
}

/// Source string recorded on every LEARNED workspace conda fact constraint.
///
/// Rendered verbatim into the conflict prose (`constraint::conflict_from_active`
/// formats "`<spec>` required by <source>"), so it must read as an actionable
/// sentence on its own.
pub const LEARNED_WORKSPACE_FACT_SOURCE: &str =
    "workspace conda fact (learned: selected by every consuming env's conda solve)";

/// Source prefix recorded on every constraint that carries a co-activated
/// sibling pack's RESOLVED pin (`co-activated-sibling-pin:<bundle>`).
///
/// Two packs installed into the same prefix must agree on every shared dist,
/// so once a sibling has locked, its resolved versions constrain this pack's
/// closure (F30). Like a LEARNED conda fact the pin is ADVISORY: a sibling
/// that pinned a version this closure genuinely cannot use yields under uv's
/// own sentence instead of failing the pack.
pub const COACTIVATED_SIBLING_PIN_SOURCE_PREFIX: &str = "co-activated-sibling-pin:";

/// Constraint sources that are ADVISORY and therefore yield to a hard
/// requirement inside the closure, rather than failing the pack.
///
/// DECLARED operator intent (workspace conda facts, manifest pins) is never
/// in this set: it keeps its own loud recovery.
pub(crate) fn is_yieldable_advisory_source(source: &str) -> bool {
    source == LEARNED_WORKSPACE_FACT_SOURCE
        || source.starts_with(COACTIVATED_SIBLING_PIN_SOURCE_PREFIX)
}

/// The same question asked of a RENDERED provenance sentence rather than the
/// bare `ConstraintProvenance::source`.
///
/// p6z pair 1 found this the hard way. `is_yieldable_advisory_source` compares
/// for EQUALITY, which is right where it is called: those callers hold the
/// provenance record and its `source` IS the constant. A `Constraint` reaching
/// `constraint::finalize` carries the sentence a human reads --
///
/// ```text
/// uv constraint `setuptools==84.0.0` from workspace conda fact (learned:
/// selected by every consuming env's conda solve) `precise-consuming-envs`
/// (conda `setuptools==84.0.0`)
/// ```
///
/// -- which CONTAINS the constant and is not equal to it, so the learned-fact
/// yield never fired in arm 5784994 and `flashsac-pack` still dropped its 13
/// roots. Substring, not equality, and only for the rendered form.
pub(crate) fn is_learned_advisory_sentence(sentence: &str) -> bool {
    is_yieldable_advisory_source(sentence)
        || sentence.contains(LEARNED_WORKSPACE_FACT_SOURCE)
        || sentence.contains(COACTIVATED_SIBLING_PIN_SOURCE_PREFIX)
}

/// Human label for the advisory constraint class that lost, for the yield
/// warning. Naming the real owner is load-bearing: a sibling pin reported as
/// a "learned conda fact" sends the reader to the wrong producer.
fn advisory_source_label(source: &str) -> String {
    match source.strip_prefix(COACTIVATED_SIBLING_PIN_SOURCE_PREFIX) {
        Some(bundle) => format!("co-activated sibling pin from {bundle}"),
        None => "learned conda fact".to_string(),
    }
}

/// Turn the workspace's SOLVED conda versions -- transitives included -- into
/// uv `constraint-dependencies`.
///
/// F13. `workspace_fact_constraints` only ever fed uv the DECLARED conda facts
/// (`common_conda_versions`, filtered to names every consumer declares). A
/// conda record that no manifest names but every consuming env's solve
/// selected was therefore invisible to `uv lock`: the pack's closure resolved
/// that name's dependents blind (newest-wins) and only collided with the conda
/// side afterwards, at conda run-dependency emission, where the carry is
/// silently omitted. Measured shape (v13/v16 backend logs):
/// `protomotions-deps-pack` locked `transformers==5.15.1` (needs
/// `huggingface-hub>=1.5.0,<2.0`) against a workspace whose envs had already
/// solved `huggingface_hub 0.36.0` -- a transitive of the envs' conda
/// `transformers 4.57.6`, hence never a declared fact.
///
/// These are LEARNED facts, not operator intent, so they are tagged
/// [`Provenance::UvConstraint`] rather than
/// [`Provenance::WorkspaceCondaFact`]: authoritative for solving and for
/// conflict attribution, but they must not arm the Rule-3 conda-routing
/// repairs reserved for precise declared facts. Their `source` says "learned"
/// so a conflict message can name which side is which.
///
/// * `solved_versions`: canonical conda name -> exact selected version, agreed
///   by every precise consuming environment (`common_selected_versions`).
/// * `name_map`: the pack's own PyPI->conda map, inverted to recover the PyPI
///   spelling. A declared edge is identity proof and always wins.
/// * `global_name_map`: the parselmouth-backed pypi->conda table, used ONLY as
///   a veto. A learned fact is never renamed through a guessed alias -- but a
///   conda name that some OTHER PyPI distribution demonstrably claims (conda
///   `pytorch` is claimed by pypi `torch`) must not be pinned under its own
///   spelling either, or a transitive `pytorch 2.10.0` record would manufacture
///   a hard pin on the unrelated PyPI `pytorch` shim. Identity is used when the
///   table claims the name for itself (`huggingface-hub` -> `huggingface_hub`)
///   or does not know it at all.
/// * `already`: constraints already assembled (declared facts). A name they
///   cover keeps the declared line; a learned float never overwrites intent.
/// * `excluded`: canonical PyPI names the pack overrides by hand.
/// * `target_python`: the python minor THIS bundle resolves for. Learned facts
///   are ADVISORY, and a fact learned under a different interpreter is not a
///   fact about this closure at all: the consuming envs' solve for python 3.11
///   selected `zipp 3.21.0`, whose PyPI distribution declares
///   `Requires-Python >=3.9`, so injecting it into a python-3.8 bundle makes
///   every dependent (`etils[epath]`) unsatisfiable (F13 turn 5, cert4 backend
///   log 20:04:08). `solved_versions` carries the envs' own `python` record, so
///   the comparison needs no extra plumbing; when it is absent or unparseable
///   the facts are injected as before and the classifier is the safety net.
pub fn learned_fact_constraints(
    solved_versions: &BTreeMap<String, String>,
    name_map: &NameMap,
    global_name_map: &crate::handler::PypiToCondaMap,
    already: &ConstraintSet,
    excluded: &BTreeSet<String>,
    env: &str,
    target_python: &str,
) -> ConstraintSet {
    // Provenance check FIRST: nothing learned under another interpreter is
    // carried in, so the classifier never has to unwind a whole workspace's
    // worth of facts one re-lock at a time.
    if let (Some(learned_python), Some(target)) = (
        solved_versions.get("python").and_then(|v| python_minor(v)),
        python_minor(target_python),
    ) && learned_python != target
    {
        tracing::debug!(
            env = %env,
            learned_python = %format!("{}.{}", learned_python.0, learned_python.1),
            target_python = %format!("{}.{}", target.0, target.1),
            facts = solved_versions.len(),
            "learned conda facts skipped wholesale: they were selected by a \
             conda solve for a different python minor than this bundle targets, \
             so they are not facts about this closure",
        );
        return ConstraintSet::default();
    }
    // Invert pypi->conda from the pack's declared map only. BTreeMap order
    // makes the alphabetically-first PyPI name win a conda-name collision.
    let mut conda_to_pypi: BTreeMap<PypiKey, PypiKey> = BTreeMap::new();
    for (pypi, target) in name_map {
        let Some(conda) = target.mapped_name() else {
            continue;
        };
        conda_to_pypi
            .entry(conda.key())
            .or_insert_with(|| pypi.clone());
    }
    // Deterministic claimant per conda name: sort the HashMap's pypi keys.
    let mut global_sorted: Vec<(&String, &Vec<String>)> = global_name_map.iter().collect();
    global_sorted.sort_by_key(|(pypi, _)| (*pypi).clone());
    let mut conda_claimants: BTreeMap<PypiKey, PypiKey> = BTreeMap::new();
    for (pypi, condas) in global_sorted {
        for conda in condas {
            conda_claimants
                .entry(CondaName::new(conda.clone()).key())
                .or_insert_with(|| PypiKey::from_pypi(pypi));
        }
    }

    let mut set = ConstraintSet::default();
    for (conda_name, version) in solved_versions {
        if is_conda_only_name(conda_name) {
            continue;
        }
        // A solved version is always exact; anything unparseable as PEP 440
        // (conda-only epoch/build spellings) is not a pin uv can honor.
        let Ok(parsed) = uv_pep508::uv_pep440::Version::from_str(version) else {
            continue;
        };
        // ... and neither is one that PARSES but under a DIFFERENT scheme.
        // conda and PyPI do not share a version grammar: conda's tzdata
        // `2026c` is a plain release in conda's calendar scheme, but PEP 440
        // reads the trailing `c` as a release-candidate marker and normalizes
        // it to `2026rc0` -- a version tzdata never published on PyPI, so the
        // injected `tzdata==2026rc0` made every dependent (`pandas==2.3.3`)
        // unsatisfiable (F13 turn 4, cert3 backend log 19:37:26). Only a
        // spelling that survives PEP 440 normalization UNCHANGED is a fact
        // about the PyPI side; a workspace that really pinned a pre-release
        // spells it the PyPI way (`2.1.0rc1`) and is kept.
        if parsed.to_string() != *version {
            tracing::debug!(
                conda_package = %conda_name,
                conda_version = %version,
                pep440 = %parsed,
                "learned conda fact skipped: its PEP 440 translation is a \
                 different version than conda's spelling (version-scheme \
                 mismatch), so it cannot be asserted about PyPI",
            );
            continue;
        }
        let conda_key = CondaName::new(conda_name.clone()).key();
        let pypi_name = match conda_to_pypi.get(&conda_key) {
            // A declared edge is identity proof.
            Some(mapped) => mapped.clone(),
            None => match conda_claimants.get(&conda_key) {
                // Claimed by a DIFFERENT PyPI distribution: neither spelling is
                // a fact this pass may assert. Fail closed.
                Some(claimant) if claimant != &conda_key => continue,
                _ => conda_key.clone(),
            },
        };
        let pypi_name = pypi_name.into_string();
        if excluded.contains(&pypi_name)
            || already.provenance.contains_key(&pypi_name)
            || set.provenance.contains_key(&pypi_name)
        {
            continue;
        }
        let line = format!("{pypi_name}=={version}");
        set.constraints.push(line.clone());
        set.provenance.insert(
            pypi_name,
            ConstraintProvenance {
                constraint: line,
                conda_name: conda_name.clone(),
                conda_version: format!("=={version}"),
                source: LEARNED_WORKSPACE_FACT_SOURCE.to_string(),
                env: env.to_string(),
                provenance: Provenance::UvConstraint,
            },
        );
    }
    set.constraints.sort();
    set
}

/// PyPI families whose published release line tracks the CUDA toolkit
/// MAJOR version 1:1, the same way conda-forge's `cuda-version`
/// metapackage anchors the conda side (`cuda-bindings` releases 12.x
/// against CUDA 12, 13.x against CUDA 13, with no narrower
/// compatibility range published on either side). When a workspace's
/// consuming env(s) pin `cuda-version` to some major X, uv must be
/// capped to the same line up front — otherwise its resolver is free
/// to pick e.g. `cuda-bindings==13.3.1` purely from PyPI metadata,
/// which the auto-route co-install check then has to catch AFTER the
/// fact and un-route (the incident this table exists to pre-empt:
/// `cuda-bindings ==13.3.1`'s conda variant requires `cuda-version
/// >=13,<14` against a workspace pinned to `cuda-version 12.9`).
///
/// Deliberately NOT included: `nvidia-*-cuXX` wheels (e.g.
/// `nvidia-cublas-cu12`) and `cupy-cuda11x`/`cupy-cuda12x` — those
/// already encode the CUDA major IN THE PACKAGE NAME, so "capping a
/// version range" doesn't apply; picking the wrong one is a
/// name-selection problem handled by the existing pypi<->conda name
/// map, not a version constraint.
pub const CUDA_MAJOR_TRACKED_PYPI_FAMILIES: &[&str] = &["cuda-bindings", "cuda-python"];

/// Extract a CUDA major version (e.g. `12`) from the first parseable
/// `cuda-version` conda spec string (`"==12.9"`, `">=12.8,<13"`,
/// `"12"`, ...). Only the leading digit run is read — sufficient to
/// recover the major line these specs always anchor on. `None` when no
/// spec yields a leading integer.
pub fn cuda_major_from_specs(specs: &[String]) -> Option<u32> {
    specs.iter().find_map(|spec| {
        let s = spec.trim();
        let start = s.find(|c: char| c.is_ascii_digit())?;
        s[start..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .ok()
    })
}

/// Constraint lines capping [`CUDA_MAJOR_TRACKED_PYPI_FAMILIES`] to the
/// given CUDA major (`>=X,<X+1`, or `==X.*` when `X+1` cannot be
/// represented). Harmless to add unconditionally: a uv constraints
/// file entry for a package absent from the resolved graph is simply
/// never applied (constraints never pull in a package on their own), so
/// these are only load-bearing for bundles that actually depend on one
/// of the tracked families.
pub fn cuda_family_constraints(cuda_major: u32) -> Vec<(&'static str, String)> {
    let constraint = match cuda_major.checked_add(1) {
        Some(cuda_ceiling) => format!(">={cuda_major},<{cuda_ceiling}"),
        None => format!("=={cuda_major}.*"),
    };
    CUDA_MAJOR_TRACKED_PYPI_FAMILIES
        .iter()
        .map(|name| (*name, constraint.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// Ephemeral project synthesis
// ---------------------------------------------------------------------------

/// `(lower, upper)` bounds spanning the target python minor: `"3.12"`
/// (or `"3.12.4"`) -> `("3.12", "3.13")`. `None` when the string does
/// not start with a parseable `major.minor`.
pub fn python_minor_bounds(python_version: &str) -> Option<(String, String)> {
    let python = normalized_python_minor(python_version).ok()?;
    Some((
        python.version(),
        format!("{}.{}", python.major, python.minor.checked_add(1)?),
    ))
}

/// `tool.uv.environments` marker restricting universal resolution to the
/// single (python minor, platform) environment retread materializes for.
///
/// The python clause prunes marker-dead branches (e.g. aiohttp's
/// `idna-ssl ; python_version < '3.7'`) from the resolve so they never
/// need per-pack `retread-drop-deps`; the platform clause does the same
/// for foreign platforms. `None` only when BOTH halves are unknown
/// (unparseable python AND noarch/unknown subdir); tag selection in
/// [`parse_pylock_closure`] still enforces the platform either way.
pub fn environment_marker(python_version: &str, conda_subdir: &str) -> Option<String> {
    let python_clause = python_minor_bounds(python_version)
        .map(|(lo, hi)| format!("python_version >= '{lo}' and python_version < '{hi}'"));
    let platform_clause = match conda_subdir {
        "linux-64" => Some(("linux", "x86_64")),
        "linux-aarch64" => Some(("linux", "aarch64")),
        "linux-ppc64le" => Some(("linux", "ppc64le")),
        "osx-64" => Some(("darwin", "x86_64")),
        "osx-arm64" => Some(("darwin", "arm64")),
        "win-64" => Some(("win32", "AMD64")),
        _ => None,
    }
    .map(|(platform, machine)| {
        format!("sys_platform == '{platform}' and platform_machine == '{machine}'")
    });
    match (python_clause, platform_clause) {
        (Some(py), Some(plat)) => Some(format!("{py} and {plat}")),
        (Some(py), None) => Some(py),
        (None, Some(plat)) => Some(plat),
        (None, None) => None,
    }
}

/// Decide which built-in Windows-only shim names
/// ([`crate::config::BUILT_IN_WIN_ONLY`]) to inject into a target's
/// override-dependencies as unmatchable-marker drops.
///
/// NVIDIA's index strips the `sys_platform == "win32"` marker from these
/// Requires-Dist lines, so [`environment_marker`] can't prune them; injecting
/// the same `name ; python_version < '0'` override the `retread-drop-deps`
/// path uses removes them from uv's resolution graph without packs having to
/// enumerate them. Semantics mirror the conda run-dep auto-drop:
///
/// * Windows targets (`win-64`, `win-32`, `win-arm64`) inject NONE — the
///   shims are legitimate there.
/// * A name the user explicitly overrode (`retread-overrides`) is skipped so
///   the override wins (re-enable on Linux).
/// * A name already in the pack's `retread-drop-deps` is skipped so there is
///   no duplicate override line.
/// * A name the user declared as an explicit TOP-LEVEL (first-party) root
///   requirement is skipped -- explicit user intent at the top level means
///   "resolve this deliberately", and a graph-wide uv override marker would
///   otherwise suppress it. Normal resolution (incl. sdist heal) handles it.
///
/// Returns the built-in names to inject, in `BUILT_IN_WIN_ONLY` order.
pub fn built_in_win_only_to_inject<'a>(
    conda_subdir: &str,
    is_overridden: impl Fn(&str) -> bool,
    pack_drop_deps: &[String],
    first_party: &[String],
) -> Vec<&'a str> {
    if matches!(conda_subdir, "win-64" | "win-32" | "win-arm64") {
        return Vec::new();
    }
    let already_dropped: BTreeSet<String> = pack_drop_deps
        .iter()
        .map(|n| canonical_conda_name(n))
        .collect();
    let first_party_names: BTreeSet<String> = first_party
        .iter()
        .map(|n| canonical_conda_name(n))
        .collect();
    crate::config::BUILT_IN_WIN_ONLY
        .iter()
        .copied()
        .filter(|name| !is_overridden(name))
        .filter(|name| !already_dropped.contains(&canonical_conda_name(name)))
        .filter(|name| !first_party_names.contains(&canonical_conda_name(name)))
        .collect()
}

/// Escape a string for a TOML basic (double-quoted) string.
fn toml_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn toml_string_array(indent: &str, items: &[String]) -> String {
    if items.is_empty() {
        return "[]".to_string();
    }
    let mut out = String::from("[\n");
    for item in items {
        out.push_str(indent);
        out.push_str("    ");
        out.push_str(&toml_str(item));
        out.push_str(",\n");
    }
    out.push_str(indent);
    out.push(']');
    out
}

/// PEP 503-ish project-name sanitization for the synthetic project.
fn project_name(bundle: &str) -> String {
    let canon = canonical_conda_name(bundle);
    format!("retread-closure-{canon}")
}

fn effective_constraints(req: &UvClosureRequest) -> ConstraintSet {
    let mut constraints = req.constraints.clone();
    for (pypi_name, conda_name, version, provenance) in req.workspace_owned.conda_providers() {
        let line = format!("{}=={version}", pypi_name.as_str());
        if !constraints.constraints.contains(&line) {
            constraints.constraints.push(line.clone());
        }
        let env = match provenance {
            Provenance::WorkspaceCondaFact(env) => env.clone(),
            _ => "precise-consuming-envs".to_string(),
        };
        constraints.provenance.insert(
            pypi_name.as_str().to_string(),
            ConstraintProvenance {
                constraint: line,
                conda_name: conda_name.as_spec().to_string(),
                conda_version: format!("=={version}"),
                source: "workspace-owned-prelock".to_string(),
                env,
                provenance: provenance.clone(),
            },
        );
    }
    constraints
}

fn effective_overrides(req: &UvClosureRequest) -> Vec<String> {
    let mut overrides = req.overrides.clone();
    for (name, provider) in &req.workspace_owned.providers {
        if matches!(provider, WorkspaceOwnedProvider::WorkspacePypi) {
            overrides.push(format!("{} ; {DROP_MARKER}", name.as_str()));
        }
    }
    overrides
}

fn effective_no_emit(req: &UvClosureRequest) -> Vec<String> {
    let mut no_emit = req.no_emit_packages.clone();
    let mut seen: BTreeSet<String> = no_emit
        .iter()
        .map(|name| canonical_conda_name(name))
        .collect();
    for name in req.workspace_owned.providers.keys() {
        if seen.insert(name.as_str().to_string()) {
            no_emit.push(name.as_str().to_string());
        }
    }
    no_emit
}

/// Render the ephemeral project's `pyproject.toml` (spec §2.1). Pure and
/// deterministic — golden-snapshot tested.
pub fn synthesize_pyproject(req: &UvClosureRequest) -> String {
    let mut out = String::new();
    out.push_str("# Generated by pixi-build-retread (retread-resolver = \"uv\"). Do not edit.\n");
    out.push_str("[project]\n");
    out.push_str(&format!(
        "name = {}\n",
        toml_str(&project_name(&req.bundle))
    ));
    out.push_str("version = \"0\"\n");
    // Bounded range (not `==X.Y.*`): the explicit upper AND lower bound
    // restricts uv's universal resolution to the one python minor retread
    // materializes for, so marker-dead branches on other pythons are never
    // resolved. Falls back to the exact-match form when the version string
    // has no parseable minor.
    let requires_python = match python_minor_bounds(&req.python_version) {
        Some((lo, hi)) => format!(">={lo},<{hi}"),
        None => format!("=={}.*", req.python_version),
    };
    out.push_str(&format!(
        "requires-python = {}\n",
        toml_str(&requires_python)
    ));
    // Self-heal repairs are appended to the project's DIRECT dependencies
    // as explicit `name==version` pins -- transitive prerelease pins (uv's
    // `explicit` prerelease policy is first-party-only) AND heal-built
    // sdist wheels (a `[tool.uv.sources]` path entry only applies to
    // first-party requirements; see `UvClosureRequest::explicit_pins`).
    // Ephemeral -- never touches the user's manifest.
    let mut deps = req.dependencies.clone();
    for (name, version) in &req.explicit_pins {
        deps.push(format!("{}=={}", canonical_conda_name(name), version));
    }
    out.push_str(&format!(
        "dependencies = {}\n",
        toml_string_array("", &deps)
    ));

    out.push_str("\n[tool.uv]\n");
    if let Some(marker) = environment_marker(&req.python_version, &req.conda_subdir) {
        out.push_str(&format!("environments = [{}]\n", toml_str(&marker)));
    }
    // sdists are never built by uv (spec §8.2): retread's source_build
    // path owns builds. An sdist-only transitive fails the lock loudly.
    out.push_str("no-build = true\n");
    // Matches the installer's index semantics (installer.rs build_uv_args).
    out.push_str("index-strategy = \"unsafe-best-match\"\n");
    // Packages that publish ONLY pre-releases (e.g. tinyobjloader
    // 2.0.0rc13) resolve without a per-pack override; stable releases
    // still win everywhere else. Config-file-class key: also passed as
    // a CLI flag on `uv lock` (see compute_closure) because UV_NO_CONFIG
    // strips it from this table on uv 0.11.x.
    out.push_str("prerelease = \"if-necessary-or-explicit\"\n");
    let constraints = effective_constraints(req);
    if !constraints.constraints.is_empty() {
        out.push_str(&format!(
            "constraint-dependencies = {}\n",
            toml_string_array("", &constraints.constraints)
        ));
    }
    // User overrides first, then drop-dep unmatchable markers (A3).
    let overrides = effective_overrides(req);
    if !overrides.is_empty() {
        out.push_str(&format!(
            "override-dependencies = {}\n",
            toml_string_array("", &overrides)
        ));
    }

    for url in &req.index_urls {
        out.push_str("\n[[tool.uv.index]]\n");
        out.push_str(&format!("url = {}\n", toml_str(url)));
    }

    if !req.built_wheel_sources.is_empty() {
        out.push_str("\n[tool.uv.sources]\n");
        for (name, path) in &req.built_wheel_sources {
            out.push_str(&format!(
                "{} = {{ path = {} }}\n",
                canonical_conda_name(name),
                toml_str(&path.to_string_lossy())
            ));
        }
    }
    out
}

/// Serialize the provenance table to the JSON shape of spec §2.2
/// (`constraints.provenance.json`).
pub fn provenance_json(set: &ConstraintSet) -> Result<String> {
    serde_json::to_string_pretty(&set.provenance).context("serializing constraint provenance")
}

// ---------------------------------------------------------------------------
// pylock.toml (PEP 751) parsing -> lock shapes
// ---------------------------------------------------------------------------

/// Parse a PEP 751 `pylock.toml` into lock-shaped wheels + pins.
///
/// * One wheel is selected per package by tag priority
///   (`crate::pypi::score_wheel`) for `target`.
/// * `exclude`: PEP 503-canonical names filtered from the closure. This
///   post-parse filter is the *authoritative* routing mechanism; the
///   `--no-emit-package` export flags are an optimization (AMENDMENT A1).
/// * Packages sourced from a local directory / vcs / archive (retread's
///   own built wheels via `tool.uv.sources`) contribute a pin but no
///   index wheel — retread merges its built wheels separately.
/// * Index wheels missing a sha256 are a hard error (spec §8.4); an
///   index package with no tag-compatible wheel (e.g. sdist-only under
///   `no-build`) is a hard error naming the package.
pub fn parse_pylock_closure(
    text: &str,
    target: &WheelTarget,
    exclude: &BTreeSet<String>,
    uv_version: &str,
) -> Result<UvClosure> {
    let doc: toml::Value = toml::from_str(text).context("parsing pylock.toml")?;
    let packages = doc
        .get("packages")
        .and_then(|p| p.as_array())
        .ok_or_else(|| anyhow!("pylock.toml: missing [[packages]] array"))?;

    let mut wheels: Vec<LockWheel> = Vec::with_capacity(packages.len());
    let mut pins: BTreeMap<String, String> = BTreeMap::new();

    for pkg in packages {
        let name = pkg
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("pylock.toml: package missing `name`"))?;
        let canon = canonical_conda_name(name);
        if exclude.contains(&canon) {
            continue;
        }
        let version = pkg.get("version").and_then(|v| v.as_str()).unwrap_or("");

        // Local sources (our own built wheels / editable checkouts):
        // pin only, no index wheel.
        let is_local = pkg.get("directory").is_some()
            || pkg.get("vcs").is_some()
            || pkg.get("archive").is_some();
        if is_local {
            if !version.is_empty() {
                pins.insert(canon, version.to_string());
            }
            continue;
        }

        if version.is_empty() {
            bail!("pylock.toml: index package `{name}` missing `version`");
        }

        let wheel_entries = pkg
            .get("wheels")
            .and_then(|w| w.as_array())
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        if wheel_entries.is_empty() {
            bail!(
                "package `{name}=={version}` has no wheels in the exported closure \
                 (sdist-only under `no-build = true`?). Route it to conda via \
                 `retread-conda-deps`, add a git/path source entry, or drop it."
            );
        }

        // Select ONE wheel by tag priority for (python, platform).
        let mut best: Option<(i64, &toml::Value, String)> = None;
        for w in wheel_entries {
            // `+` in a PEP 440 local version is percent-encoded as `%2B`
            // wherever the name is carried through a URL. The `url` fallback
            // below always decoded; `name` did not, and uv populates `name`
            // from the artifact URL for index entries served that way. The
            // encoded form then travels as a literal filename all the way to
            // courier staging, which rejects it minutes into a build:
            //   "courier recorded wheel filename has an invalid PEP 427
            //    version field: `2.5.1%2Bcu124`"
            // Decode both sources. It is a no-op for already-literal names.
            let decode = |raw: &str| {
                percent_encoding::percent_decode_str(raw)
                    .decode_utf8_lossy()
                    .into_owned()
            };
            let filename = w
                .get("name")
                .and_then(|v| v.as_str())
                .map(decode)
                .or_else(|| {
                    w.get("url")
                        .and_then(|v| v.as_str())
                        .and_then(|u| u.rsplit('/').next())
                        .map(decode)
                });
            let Some(filename) = filename else { continue };
            let score = crate::pypi::score_wheel(&filename, target);
            if score >= 0 && best.as_ref().is_none_or(|(s, _, _)| score > *s) {
                best = Some((score, w, filename));
            }
        }
        let Some((_, wheel, filename)) = best else {
            let glibc_hint = match target.max_glibc {
                Some((maj, min)) => format!(
                    " manylinux ceiling in effect: glibc {maj}.{min} (max of \
                     declared system-requirements libc and host glibc). If the \
                     runtime env provides a newer glibc, declare it: \
                     `[system-requirements] libc = \"X.Y\"` (pixi < 0.71) or the \
                     rich `platforms = [{{ platform = ..., glibc = \"X.Y\" }}]` \
                     form (pixi >= 0.71)."
                ),
                None => String::new(),
            };
            bail!(
                "package `{name}=={version}`: none of its {} wheel(s) is compatible \
                 with python {} on {} (tag selection). If only an sdist fits, route \
                 it via `retread-conda-deps` or a source entry.{glibc_hint}",
                wheel_entries.len(),
                target.python_version,
                target.conda_subdir,
            );
        };
        let url = wheel
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("pylock.toml: wheel `{filename}` missing `url`"))?;
        // Indexes without hash fragments in their simple API (pypi.nvidia.com)
        // export hashless pylock entries. Leave the hash empty here; the
        // caller fetches those exact artifact bytes once and records the
        // measured sha256, so the shipped lock is still fully hashed and the
        // installer's Origin::Index contract (url + sha256) holds.
        let sha256 = wheel
            .get("hashes")
            .and_then(|h| h.get("sha256"))
            .and_then(|v| v.as_str());
        if sha256.is_none() {
            tracing::warn!(
                wheel = %filename,
                "pylock.toml: index wheel has no sha256; will hash the fetched \
                 artifact bytes"
            );
        }

        pins.insert(canon.clone(), version.to_string());
        wheels.push(LockWheel {
            name: canon,
            version: version.to_string(),
            origin: Origin::Index,
            filename,
            url: Some(url.to_string()),
            sha256: sha256.map(str::to_string),
            requires_dist: Vec::new(),
            must_ship: false,
            upstream_url: None,
            git_source: None,
            sdist_source: None,
        });
    }

    Ok(UvClosure {
        wheels,
        pins,
        uv_version: uv_version.to_string(),
        auto_routed: Vec::new(),
        auto_dropped: BTreeSet::new(),
        effective_input_requirements: None,
        dependency_graph: UvDependencyGraph::default(),
    })
}

/// Backfill sha256 for index wheels whose source index served no hash
/// (pypi.nvidia.com's simple API). Fetches each exact artifact URL once and
/// records the measured digest, preserving the installer's Origin::Index
/// url+sha256 contract without refusing hashless indexes.
pub(crate) async fn hash_unhashed_index_wheels(closure: &mut UvClosure) -> Result<()> {
    use sha2::{Digest, Sha256};
    let mut client = None;
    for wheel in &mut closure.wheels {
        if wheel.origin != Origin::Index || wheel.sha256.is_some() {
            continue;
        }
        let url = wheel.url.as_deref().ok_or_else(|| {
            anyhow!(
                "index wheel `{}` has neither url nor sha256 in the exported closure",
                wheel.filename
            )
        })?;
        let client = match &mut client {
            Some(client) => client,
            slot => slot.insert(
                reqwest::Client::builder()
                    .user_agent(crate::repodata::HTTP_USER_AGENT)
                    .build()
                    .context("building HTTP client for wheel hashing")?,
            ),
        };
        let response = client
            .get(url)
            .send()
            .await
            .with_context(|| format!("fetching unhashed index wheel {url}"))?;
        if !response.status().is_success() {
            bail!(
                "HTTP {} fetching unhashed index wheel {url}",
                response.status()
            );
        }
        let bytes = response
            .bytes()
            .await
            .with_context(|| format!("reading unhashed index wheel {url}"))?;
        let digest = Sha256::digest(&bytes);
        let mut hex = String::with_capacity(64);
        for byte in digest {
            hex.push_str(&format!("{byte:02x}"));
        }
        tracing::info!(wheel = %wheel.filename, sha256 = %hex, "hashed index wheel bytes");
        wheel.sha256 = Some(hex);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Conflict attribution (uv stderr x constraint provenance)
// ---------------------------------------------------------------------------

/// One attributed conflict: a constrained package named in uv's error
/// text, joined back to its conda source via the provenance table.
#[derive(Debug, Clone, Serialize)]
pub struct ConflictAttribution {
    /// PyPI package name (provenance key).
    pub package: String,
    /// Requirement range uv reported for the package, when parseable
    /// from the message (`None` otherwise — never block on parse
    /// quality, spec §4a).
    pub required: Option<String>,
    /// The conda-derived constraint the requirement collided with.
    pub conflicting_constraint: String,
    /// Provenance of that constraint.
    pub conda_source: ConstraintProvenance,
}

/// One graph-wide Rule-3 uv override learned from a precise workspace-solved
/// conda fact. Workspace-owned drops are planned separately before locking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceFactOverride {
    /// Canonical PyPI name uv resolves.
    pub pypi_name: String,
    /// PEP 440 version selected by every precise consuming environment's
    /// conda solve.
    pub version: String,
}

impl WorkspaceFactOverride {
    fn requirement(&self) -> String {
        format!("{}=={}", self.pypi_name, self.version)
    }
}

/// Structured signal from [`compute_closure`] to
/// [`with_workspace_fact_overrides`]. Ordinary resolution errors remain
/// ordinary `anyhow` errors and never enter this recovery path.
#[derive(Debug, Clone)]
struct WorkspaceFactOverrideNeeded {
    fact: WorkspaceFactOverride,
    upstream_pin: String,
    original_error: String,
}

impl std::fmt::Display for WorkspaceFactOverrideNeeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.original_error)
    }
}

impl std::error::Error for WorkspaceFactOverrideNeeded {}

/// Parse one atomic, non-wildcard PEP 440 `==`/`===` pin. Returning the full
/// specifier set lets callers use PEP 440 containment (rather than textual
/// version inequality) for local versions, epochs, and normalized spellings.
fn exact_pep440_pin(
    raw: &str,
) -> Option<(
    uv_pep508::uv_pep440::VersionSpecifiers,
    uv_pep508::uv_pep440::Version,
)> {
    use uv_pep508::uv_pep440::{Operator, Version, VersionSpecifiers};

    let specs = VersionSpecifiers::from_str(raw.trim()).ok()?;
    let one: Vec<_> = specs.iter().collect();
    if one.len() != 1 || !matches!(one[0].operator(), Operator::Equal | Operator::ExactEqual) {
        return None;
    }
    let raw_version = raw
        .trim()
        .strip_prefix("===")
        .or_else(|| raw.trim().strip_prefix("=="))?
        .trim();
    if raw_version.is_empty() || raw_version.contains('*') {
        return None;
    }
    let version = Version::from_str(raw_version).ok()?;
    Some((specs, version))
}

fn exact_requirement_pin(
    raw: &str,
) -> Option<(
    String,
    uv_pep508::uv_pep440::VersionSpecifiers,
    uv_pep508::uv_pep440::Version,
)> {
    let req: Requirement = crate::pep508_lenient::parse_requirement_lenient(raw).ok()?;
    let uv_pep508::VersionOrUrl::VersionSpecifier(specs) = req.version_or_url.as_ref()? else {
        return None;
    };
    let rendered = specs.to_string();
    let (exact, version) = exact_pep440_pin(&rendered)?;
    Some((canonical_conda_name(req.name.as_ref()), exact, version))
}

fn request_has_direct_root(req: &UvClosureRequest, name: &str) -> bool {
    req.dependencies.iter().any(|raw| {
        let root: Result<Requirement, _> = crate::pep508_lenient::parse_requirement_lenient(raw);
        root.is_ok_and(|root| {
            canonical_conda_name(root.name.as_ref()) == canonical_conda_name(name)
        })
    })
}

fn override_name(raw: &str) -> Option<String> {
    let req: Requirement = crate::pep508_lenient::parse_requirement_lenient(raw).ok()?;
    Some(canonical_conda_name(req.name.as_ref()))
}

/// Decide every workspace-owned omission before uv's first lock from typed
/// ownership and a positive structured conda co-solve. The plan is inert for
/// unrelated packages: conda providers are constraints/local candidates, not
/// synthetic roots, so they participate only when uv's real graph names them.
pub async fn plan_workspace_owned_prelock<C, CF>(
    req: &UvClosureRequest,
    direct_pypi: &BTreeSet<PypiKey>,
    conda_candidates: Vec<WorkspaceCondaProvider>,
    excluded: &BTreeSet<PypiKey>,
    co_solve: &C,
) -> WorkspaceOwnedPlan
where
    C: Fn(Vec<CondaRouteSpec>) -> CF,
    CF: std::future::Future<Output = CoInstallVerdict>,
{
    let has_explicit_override = |name: &PypiKey| {
        req.overrides
            .iter()
            .filter_map(|line| override_name(line))
            .any(|existing| existing == name.as_str())
    };
    let mut plan = WorkspaceOwnedPlan::default();
    for name in direct_pypi {
        if excluded.contains(name)
            || request_has_direct_root(req, name.as_str())
            || has_explicit_override(name)
        {
            continue;
        }
        plan.providers
            .insert(name.clone(), WorkspaceOwnedProvider::WorkspacePypi);
    }

    let mut eligible = BTreeMap::new();
    for candidate in conda_candidates {
        if plan.providers.contains_key(&candidate.pypi_name)
            || excluded.contains(&candidate.pypi_name)
            || request_has_direct_root(req, candidate.pypi_name.as_str())
            || has_explicit_override(&candidate.pypi_name)
            || !matches!(&candidate.provenance, Provenance::WorkspaceCondaFact(_))
            || uv_pep508::uv_pep440::Version::from_str(&candidate.version).is_err()
        {
            continue;
        }
        eligible.insert(candidate.pypi_name.clone(), candidate);
    }
    if eligible.is_empty() {
        return plan;
    }

    let routes: Vec<CondaRouteSpec> = eligible
        .values()
        .map(|candidate| CondaRouteSpec {
            pypi_name: candidate.pypi_name.clone(),
            conda_name: candidate.conda_name.clone(),
            spec: format!("=={}", candidate.version),
        })
        .collect();
    let Some(selection) = select_jointly_solvable_routes(Vec::new(), routes, co_solve).await else {
        return plan;
    };
    for route in selection.accepted {
        let Some(candidate) = eligible.remove(&route.pypi_name) else {
            continue;
        };
        plan.providers.insert(
            candidate.pypi_name,
            WorkspaceOwnedProvider::WorkspaceConda {
                conda_name: candidate.conda_name,
                version: candidate.version,
                provenance: candidate.provenance,
            },
        );
    }
    plan
}

/// Select the first fail-closed Rule-3 repair from attributed uv prose.
/// Attribution is already joined to constraint provenance; this layer arms
/// only for precise Rule-1 facts and only when the opposing upstream pin is
/// provably exact and excludes the conda-selected version.
/// Drop the child uv's own tracing lines before ANY classification reads the
/// text.
///
/// p6f gave the child uv `-v` plus a `RUST_LOG` filter so its work could be put
/// on the backend's timeline. That was the right call and it stays. But uv's
/// fmt layer writes those rows to the SAME stderr stream as its resolver error,
/// and everything downstream of a closure failure classifies that stream by
/// substring: `installer::is_platform_tag_conflict`,
/// `conflict_says_no_such_version`, `uv_reason_sentence`. Log noise is not
/// error text, and letting it be read as error text made the classifiers
/// answer questions about uv's debug chatter.
///
/// Measured on job 5683236 (`retread-conflict.json`, bundle `isaaclab-2.3x-pack`):
/// 3,774 lines, of which **3,762 were `DEBUG`**, 776,511 bytes in; 696 bytes of
/// real prose out. In the raw text `"platform tag"` appears (once, as
/// `DEBUG Unknown platform tag in wheel tag: win_ia64`) and `manylinux` appears
/// 61 times, so the loose platform-tag test fired and the closure `bail!`ed
/// before the fact-yield recovery could drop the offending sibling pin. In the
/// stripped text both counts are ZERO and the actual error is legible:
///
///     x No solution found when resolving dependencies for split (...):
///     `-> Because isaacsim-core==5.1.0.0 depends on packaging==23.0 and
///        packaging==26.3, we can conclude that isaacsim-core==5.1.0.0 cannot
///        be used.
///
/// uv's fmt layer prints no timestamp and no target, so a tracing row is
/// recognised by its leading level token alone. `warning:` / `error:` lines are
/// uv's own diagnostics in prose and are KEPT; so is every unprefixed line,
/// including the box-drawing continuation lines that carry the conflict body.
///
/// The RAW text is still what `retread-conflict.json` records and what the
/// backend log echoes -- forensics keep everything, classification sees only
/// the error.
pub(crate) fn strip_child_log_lines(stderr: &str) -> String {
    stderr
        .lines()
        .filter(|line| {
            !matches!(
                line.trim_start().split(' ').next(),
                Some("DEBUG") | Some("TRACE")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Total attempts for ONE Pass-A `uv lock` whose failure is a KNOWN-TRANSIENT
/// index-io failure (p6ab / C22-4).
///
/// Three, matching `source_build::UV_TRANSIENT_BUILD_ATTEMPTS`: an index that
/// 503s three times in a row across a backoff is not having a blip, and the
/// operator must hear about it rather than get a lock resolved under a policy
/// nobody asked for.
const UV_CLOSURE_TRANSIENT_ATTEMPTS: usize = 3;

/// First backoff before a transient Pass-A retry; doubled per attempt. Short
/// under `cfg(test)` so the guard can exercise the policy without a real wait.
const UV_CLOSURE_TRANSIENT_BASE_DELAY_MS: u64 = if cfg!(test) { 10 } else { 2_000 };

/// Classify a failed Pass-A `uv lock` stderr as a KNOWN-TRANSIENT INDEX-IO
/// failure, or not (p6ab / C22-4).
///
/// WHY THIS EXISTS. `compute_closure_for_target` had exactly one classifier on
/// the Pass A failure branch -- `installer::is_platform_tag_conflict` -- so
/// EVERY other Pass A failure escalated into Pass B, and Pass B runs
/// `--prerelease allow` ([`LockRelaxations::PASS_B_AUTO`] /
/// [`LockRelaxations::PASS_B_NEVER`]). Measured, C22 arm A5 (job `5804122`,
/// `bundle=robogen-pack`): one child exited 2 with
/// `HTTP status server error (503 Service Unavailable) for url
/// (https://pypi.nvidia.com/pybullet/)`, the successor child ran Pass B, and
/// Pass B took `pydantic==2.14.0b1` where Pass A had taken `2.13.5`.
///
/// HOW THAT REACHES THE LOCK, precisely -- Pass B's own resolution does NOT
/// ship (`invalidate_cached_closure` runs unconditionally after it and the
/// arm always returns `Err`). What ships is the HEAL: Pass B's offenders are
/// read structurally out of its relaxed pylock and re-injected into the next,
/// restricted Pass A as explicit first-party `name==version` pins -- the
/// `transitive prerelease ... pinned as an explicit first-party requirement`
/// row. In C22, `transitive prerelease pydantic==2.14.0b1 pinned ...` appears
/// on `robogen-pack` in arm A5 and in NONE of the other nine arms. `pydantic
/// -core==2.48.0` then had no conda build to pin, the auto-router left four
/// packages un-routed, the pack's generated recipe's depends/constrains
/// changed, its build hash changed, and the LOCK differed by 46 lines. The 503
/// was on `pybullet`; the version that moved was `pydantic`. Ten arms, one
/// transient, one divergent lock -- 10 of 10.
///
/// TWO RULES, both earned:
///
/// 1. **Index-io classes only.** A resolution conflict is not transient and
///    retrying it just pays for it twice. This function delegates first to
///    `source_build::uv_transient_failure_class` (p5t) so the two paths cannot
///    drift, then adds the transport classes a RESOLVER child can hit that a
///    BUILD child could not.
/// 2. **Never read the resolver's own prose.** uv writes its conflict report
///    to the same stream, and that report quotes package names, URLs and
///    whatever a `Caused by:` chain said earlier in the run. Classification
///    therefore reads only the text BEFORE
///    [`uv_conflict_report`]'s PRELUDE half: a transport signature that
///    appears only inside a real report is part of the report, not a blip.
pub(crate) fn uv_closure_transient_class(stderr: &str) -> Option<&'static str> {
    let (prelude, _report) = uv_conflict_report(stderr);
    // p5t's list first: one owner for the classes both paths share.
    if let Some(class) = crate::source_build::uv_transient_failure_class(prelude) {
        return Some(class);
    }
    // 5xx from an index. `HTTP status server error` is uv's own wording for
    // the whole 5xx family; the bare codes catch a reqwest chain that printed
    // the status without that prefix.
    if prelude.contains("HTTP status server error")
        || prelude.contains("500 Internal Server Error")
        || prelude.contains("502 Bad Gateway")
        || prelude.contains("503 Service Unavailable")
        || prelude.contains("504 Gateway Timeout")
    {
        return Some("uv-index-http-5xx");
    }
    if prelude.contains("Connection reset by peer")
        || prelude.contains("connection closed before message completed")
        || prelude.contains("connection error")
    {
        return Some("uv-index-connection-reset");
    }
    if prelude.contains("operation timed out")
        || prelude.contains("Operation timed out")
        || prelude.contains("request or operation took longer than the configured timeout")
    {
        return Some("uv-index-timeout");
    }
    if prelude.contains("failed to lookup address information")
        || prelude.contains("Temporary failure in name resolution")
        || prelude.contains("dns error")
    {
        return Some("uv-index-dns");
    }
    None
}

/// Run Pass A, re-running the SAME command on a classified transient index
/// failure, and REFUSING to hand a transient to Pass B (p6ab / C22-4).
///
/// Returns the child's `Output` for every outcome Pass B is allowed to see: a
/// success, or a failure that is NOT a known transient. A transient that
/// survives [`UV_CLOSURE_TRANSIENT_ATTEMPTS`] returns `Err` naming the class,
/// so the caller never reaches the escalation at all.
///
/// Generic over the runner so the guard can drive it with a recorder: the
/// thing that must be asserted is the ARGV the child receives on the second
/// invocation, and that no invocation ever carries `--prerelease allow`.
async fn run_pass_a_with_transient_retry<F, Fut>(
    bundle: &str,
    lock_args: &[String],
    mut run: F,
) -> Result<std::process::Output>
where
    F: FnMut(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Result<std::process::Output>>,
{
    let started = std::time::Instant::now();
    let mut recovered_class: Option<&'static str> = None;
    for attempt in 1..=UV_CLOSURE_TRANSIENT_ATTEMPTS {
        let out = run(lock_args.to_vec()).await?;
        if out.status.success() {
            if let Some(class) = recovered_class {
                tracing::warn!(
                    class,
                    attempts = attempt,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    bundle = %bundle,
                    "uv_closure transient class={class} attempt={attempt}/{max} bundle={bundle} \
                     RECOVERED; Pass A resolved unrelaxed and Pass B was never entered",
                    max = UV_CLOSURE_TRANSIENT_ATTEMPTS,
                );
            }
            return Ok(out);
        }
        // Classify on the child's ERROR text, never on its own DEBUG/TRACE
        // rows (p6f) -- the same rule every other classifier on this branch
        // follows.
        let raw = String::from_utf8_lossy(&out.stderr).into_owned();
        let error_text = strip_child_log_lines(&raw);
        let Some(class) = uv_closure_transient_class(&error_text) else {
            // Not transient: this is Pass B's to classify, exactly as before.
            return Ok(out);
        };
        if attempt == UV_CLOSURE_TRANSIENT_ATTEMPTS {
            tracing::error!(
                class,
                attempts = attempt,
                elapsed_ms = started.elapsed().as_millis() as u64,
                bundle = %bundle,
                stderr = %error_text.trim_end(),
                "uv_closure transient class={class} attempt={attempt}/{max} bundle={bundle} \
                 EXHAUSTED",
                max = UV_CLOSURE_TRANSIENT_ATTEMPTS,
            );
            bail!(
                "uv closure Pass A for bundle `{bundle}` failed on all {max} attempts with the \
                 known-transient index class `{class}`, so it is no longer transient. REFUSING to \
                 escalate to Pass B: Pass B resolves under `--prerelease allow`, and an index \
                 outage must never be what chooses a lock's prerelease policy (C22-4). Last \
                 error:\n{}",
                error_text.trim_end(),
                max = UV_CLOSURE_TRANSIENT_ATTEMPTS,
            );
        }
        let delay_ms = UV_CLOSURE_TRANSIENT_BASE_DELAY_MS * (1_u64 << (attempt - 1));
        tracing::warn!(
            class,
            attempt,
            max_attempts = UV_CLOSURE_TRANSIENT_ATTEMPTS,
            delay_ms,
            bundle = %bundle,
            "uv_closure transient class={class} attempt={attempt}/{max} bundle={bundle}; \
             re-running the SAME Pass A command after backoff instead of relaxing to Pass B",
            max = UV_CLOSURE_TRANSIENT_ATTEMPTS,
        );
        recovered_class = Some(class);
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
    }
    unreachable!("the Pass A transient retry loop returns on its final attempt")
}

fn workspace_fact_override_needed(
    req: &UvClosureRequest,
    attributions: &[ConflictAttribution],
    original_error: &str,
) -> Option<WorkspaceFactOverrideNeeded> {
    for attribution in attributions {
        if !matches!(
            &attribution.conda_source.provenance,
            Provenance::WorkspaceCondaFact(_)
        ) || request_has_direct_root(req, &attribution.package)
        {
            continue;
        }
        let Some(required) = attribution.required.as_deref() else {
            continue;
        };
        let Some((upstream_specs, _)) = exact_pep440_pin(required) else {
            continue;
        };
        let Some((constraint_name, fact_specs, fact_version)) =
            exact_requirement_pin(&attribution.conflicting_constraint)
        else {
            continue;
        };
        if constraint_name != canonical_conda_name(&attribution.package) {
            continue;
        }
        let Some((conda_specs, conda_version)) =
            exact_pep440_pin(&attribution.conda_source.conda_version)
        else {
            continue;
        };
        // Provenance must agree with the emitted pypi constraint. If either
        // exact spec rejects the other's normalized version, the record is
        // inconsistent and cannot authorize an automatic graph rewrite.
        if !fact_specs.contains(&conda_version) || !conda_specs.contains(&fact_version) {
            continue;
        }
        // Equal/equivalent exact pins are not contradictions. This also keeps
        // `==2.10.0` compatible with a local `2.10.0+cu129` fact per PEP 440.
        if upstream_specs.contains(&fact_version) {
            continue;
        }
        return Some(WorkspaceFactOverrideNeeded {
            fact: WorkspaceFactOverride {
                pypi_name: constraint_name,
                version: fact_version.to_string(),
            },
            upstream_pin: required.to_string(),
            original_error: original_error.to_string(),
        });
    }
    None
}

/// uv's own CONCLUSION, sliced out of a verbose run's stderr.
///
/// p6r. The closure runs uv with `-v`, so its stderr carries the resolver's
/// entire exploration -- every `Adding transitive dependency`, every
/// `Recording unit propagation conflict`, every candidate it tried and then
/// backtracked past -- ahead of the report uv finally writes. Those trace
/// lines name requirements uv CONSIDERED, not requirements that hold, and
/// attributing a constraint to one of them blames a fact for a conflict that
/// never happened.
///
/// Measured, job `5742776` (`isaaclab-viral-pack`): uv's report named
/// `datasets` / `fsspec[http]` / `xxhash` / `trl` / `isaacsim[all]` and said
/// nothing at all about `protobuf`, while its trace carried
/// `Adding transitive dependency for tensorboard==2.21.0: protobuf>=6.31.1,
/// <8.0.0` -- a candidate uv itself rejected two hundred lines later
/// (`Searching for a compatible version of tensorboard (<=2.20.0)` ->
/// `Selecting: tensorboard==2.20.0`) precisely BECAUSE the learned
/// `protobuf==5.29.3` constraint was in force. Reading the trace made
/// [`learned_fact_yield_needed`] drop that constraint and re-lock without it;
/// the re-lock was free to take `tensorboard 2.21.0`, whose
/// `Requires-Dist protobuf>=6.31.1,<8` became the emitted conda `constrains`
/// row that made `viral-gpu` unsolvable. The same run dropped ~130 learned
/// facts this way, one per re-lock, in provenance (alphabetical) order.
///
/// The report is anchored on uv's own summary marker `×`, which opens the
/// failure block and appears nowhere in the trace. When there is no marker --
/// a hand-transcribed fixture, a non-resolution failure -- the resolver's own
/// log lines are stripped by level prefix instead, and if that leaves nothing
/// the whole text is returned: attribution degrades to today's behaviour
/// rather than going silent.
///
/// p6aa, boarded p6z-2 (= p6w-3). THE MARKER ANCHORS THE REPORT'S START AND
/// SAYS NOTHING ABOUT ITS END. The marker branch used to return everything
/// from that line to the end of the text, so any trace uv wrote AFTER its own
/// conclusion stayed in the slice -- and when Pass A fails, the error handed
/// up is Pass A's report followed by [`PASS_B_BANNER`] and Pass B's raw DEBUG
/// trace, so the slice swallowed a second resolver log wholesale.
///
/// `attribute_auto_imports_failure` already knew this and stripped the trace
/// again itself after calling here (p6w). `attribute_conflict` -- p6r's
/// reader, the one that decides which LEARNED workspace fact yields -- did
/// NOT, so the same text that was safe for one caller was unsafe for the
/// other. One rule in one place: the level-prefix filter now applies on BOTH
/// branches, and the marker only chooses where the slice begins.
///
/// A text whose slice contains no trace is still returned BORROWED and
/// byte-identical, so nothing changes for the ordinary single-pass failure.
///
/// p6ab COLLAPSED ITS OWN COPY OF THIS ANCHOR INTO THIS FUNCTION (B11). The
/// transient-index classifier [`uv_closure_transient_class`] needs the text
/// BEFORE uv's report, not the report itself -- a transport phrase quoted
/// inside a real `No solution found` block is part of the report, not a blip --
/// and on p6ab's base this function did not exist, so p6ab carried
/// `uv_conflict_report_offset`, a SECOND copy of the same `×` anchor. Two copies
/// of one anchor is one of them drifting later. There is now exactly one, and
/// it returns BOTH halves: `(prelude, report)`.
///
/// The PRELUDE half has its own fallback, and it is not the report's: it also
/// accepts the ASCII opener `x No solution found`. Every hand-transcribed
/// fixture in this file (`SAGE_PASS_B_STDERR` and friends) writes the ASCII
/// `x`, and a classifier that only understood the real `×` would read those
/// fixtures' conflict prose as if it were transport noise. The prelude is the
/// text BEFORE the report begins, so when there is no marker at all it is the
/// whole text -- which is the right answer for a classifier and the wrong one
/// for an attributor, which is why the two halves are computed separately and
/// returned together rather than one being derived from the other.
pub fn uv_conflict_report(stderr: &str) -> (&str, std::borrow::Cow<'_, str>) {
    let line_start = |byte: usize| stderr[..byte].rfind('\n').map_or(0, |nl| nl + 1);
    let (prelude, sliced) = match stderr.find('\u{d7}') {
        // Back up to the start of the marker's own line so the report keeps
        // its leading indentation exactly as uv wrote it.
        Some(marker) => {
            let start = line_start(marker);
            (&stderr[..start], &stderr[start..])
        }
        None => match stderr.find("No solution found") {
            Some(byte) => (&stderr[..line_start(byte)], stderr),
            None => (stderr, stderr),
        },
    };
    let kept: Vec<&str> = sliced
        .lines()
        .filter(|line| !is_uv_trace_line(line))
        .collect();
    if kept.iter().any(|line| !line.trim().is_empty()) && kept.len() != sliced.lines().count() {
        return (prelude, std::borrow::Cow::Owned(kept.join("\n")));
    }
    (prelude, std::borrow::Cow::Borrowed(sliced))
}

/// True for one line of uv's `-v` resolver log, identified by the level token
/// uv writes at the head of every such line.
fn is_uv_trace_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    ["TRACE ", "DEBUG ", "INFO ", "WARN ", "ERROR "]
        .iter()
        .any(|level| trimmed.starts_with(level))
}

/// Best-effort join of uv's conflict prose to the constraint provenance
/// table: any constrained name appearing in uv's REPORT is attributed
/// to its conda source package. Degrades gracefully — an unparseable
/// message still yields records for every constrained name it mentions.
///
/// p6r: the text searched is [`uv_conflict_report`], not the raw stderr. A
/// name that appears only in the resolver's exploration trace is not named in
/// the conflict and must not be attributed to one.
pub fn attribute_conflict(
    stderr: &str,
    provenance: &BTreeMap<String, ConstraintProvenance>,
) -> Vec<ConflictAttribution> {
    let (_prelude, report) = uv_conflict_report(stderr);
    let stderr: &str = report.as_ref();
    let mut out = Vec::new();
    for (pypi_name, prov) in provenance {
        if authority(&prov.provenance) != Authority::Authoritative {
            continue;
        }
        // Word-boundary match on the normalized name.
        //
        // The specifier capture is a whole PEP 440 specifier SET, not one
        // clause: uv writes ranges comma-joined and unspaced
        // (`mpmath>=1.1.0,<1.4`), while the commas of its surrounding PROSE
        // always carry a following space or newline. Stopping at the first
        // comma turned `>=1.1.0,<1.4` into `>=1.1.0`, i.e. turned a
        // requirement that EXCLUDES the learned `mpmath==1.4.1` into one that
        // accepts it -- so `learned_fact_yield_needed` found no contradiction
        // and the second round of the `sage-isaac-pack` chain died as a plain
        // Pass-B failure (F13 turn 3, cert2 backend log 19:12:17).
        let re = regex::Regex::new(&format!(
            r"(?i)\b{}(?:\[[^\]]*\])?((?:===|==|>=|<=|~=|!=|>|<)[0-9][^\s,)`']*(?:,(?:===|==|>=|<=|~=|!=|>|<)[0-9][^\s,)`']*)*)?",
            regex::escape(pypi_name)
        ))
        .expect("static conflict regex");
        let mut mentioned = false;
        let mut required: Option<String> = None;
        for cap in re.captures_iter(stderr) {
            let whole = cap.get(0).expect("a regex capture always has group 0");
            if stderr[whole.end()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            {
                // Project-name end boundary: `torch` must not attribute a
                // `torchvision` conflict.
                continue;
            }
            mentioned = true;
            if let Some(spec) = cap.get(1) {
                let spec = spec.as_str().trim_end_matches(['.', ',']);
                // Skip the echo of our own constraint; we want the
                // *other* side of the conflict when visible.
                if spec != prov.constraint.trim_start_matches(pypi_name.as_str()) {
                    required = Some(spec.to_string());
                    break;
                }
            }
        }
        if mentioned {
            out.push(ConflictAttribution {
                package: pypi_name.clone(),
                required,
                conflicting_constraint: prov.constraint.clone(),
                conda_source: prov.clone(),
            });
        }
    }
    out
}

// ---------------------------------------------------------------------------
// p6w: attributing a resolve failure to the injected roots that caused it
// ---------------------------------------------------------------------------

/// p6w. What the operator must DO about one dropped auto-imports root, decided
/// from uv's own clause rather than from the fact that a resolve failed.
///
/// p6u's per-ENV row already carried a remedy, but it could only ever choose
/// between "declare the platform" and "manifest finding" for a whole
/// environment at once, because the resolve-time back-off had no per-root
/// attribution to hang a remedy on. Three roots dropped together got one
/// answer; here each root gets its own, from the sentence uv wrote about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootDropRemedy {
    /// uv rejected every distribution because the only wheels published are
    /// above this workspace's manylinux ceiling. The remedy is a DECLARED
    /// platform fact, not a dropped detection (the 5.1.0.0 kit-sdk case).
    PlatformFact { major: u32, minor: u32 },
    /// The index publishes NO distribution matching the root at all for this
    /// python/platform. No declaration makes it satisfiable; the import is
    /// real and its distribution is not on this index.
    UpstreamAbsence,
    /// uv named the root in a genuine version conflict with something this
    /// request already declares. A manifest decision, not a platform one.
    ManifestFinding,
}

impl RootDropRemedy {
    /// The token the `auto_imports_root_dropped` row prints, so the row, the
    /// strict refusal and the guards all say one word.
    pub fn token(&self) -> &'static str {
        match self {
            Self::PlatformFact { .. } => "platform-fact",
            Self::UpstreamAbsence => "upstream-absence",
            Self::ManifestFinding => "manifest-finding",
        }
    }
}

impl std::fmt::Display for RootDropRemedy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PlatformFact { major, minor } => write!(
                f,
                "platform-fact: the only distributions published are above this target's \
                 manylinux ceiling; declare `[system-requirements] libc = \"{major}.{minor}\"` \
                 (or the pixi >= 0.71 `platforms` form) so the ceiling admits them"
            ),
            Self::UpstreamAbsence => f.write_str(
                "upstream-absence: the index publishes no distribution matching this root for \
                 this python and platform; no declaration makes it satisfiable, so the import \
                 needs a different distribution or a `retread-name-map` entry",
            ),
            Self::ManifestFinding => f.write_str(
                "manifest-finding: uv named this root in a genuine conflict with a requirement \
                 this request already states; declare the version this workspace intends, or \
                 relax the pin that excludes it",
            ),
        }
    }
}

/// p6w. One injected root uv's own conflict report names, with the clause it
/// was named in and the remedy that clause implies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributedRootDrop {
    /// Canonical conda name of the bundle whose resolve failed.
    pub bundle: String,
    /// The root exactly as it was injected (`etils==1.13.0`, `tqdm`).
    pub root: String,
    /// The distribution name the root names, normalized PEP 503-style.
    pub name: String,
    /// uv's OWN sentence about this root, verbatim. Never paraphrased: the
    /// whole reason this is trustworthy is that it is uv's conclusion and not
    /// retread's re-derivation of one.
    pub clause: String,
    pub remedy: RootDropRemedy,
}

/// The distribution name an injected root names: everything before the first
/// specifier, extra, marker or whitespace character, lowercased with `_`/`.`
/// folded to `-` (PEP 503).
///
/// Injected roots come from `NamingAuthority::root_specifier`, which emits
/// either `name` or `name==version` -- but this must not assume that shape,
/// because a root that ever gains an extra or a marker would otherwise be
/// matched under a name that contains a bracket and never attributed.
pub fn root_distribution_name(root: &str) -> String {
    let cut = root
        .find(|c: char| "=<>!~[; \t".contains(c))
        .unwrap_or(root.len());
    root[..cut]
        .trim()
        .to_ascii_lowercase()
        .replace(['_', '.'], "-")
}

/// The spellings one normalized distribution name appears under in resolver
/// prose: PEP 503 folds `-`, `_` and `.` together, so a text may carry any of
/// them and a matcher that knows only one of them silently misses the rest.
fn root_name_spellings(name: &str) -> Vec<String> {
    let mut out = vec![name.to_string()];
    for sep in ['_', '.'] {
        let spelled = name.replace('-', &sep.to_string());
        if spelled != name {
            out.push(spelled);
        }
    }
    out
}

/// True when uv's prose says the index holds no versions of `name` at all.
///
/// The `==`-pinned case is [`conflict_says_no_such_version`], which needs a
/// parsed version to decide whether uv's specifier covers the pin. A BARE
/// injected root has no version to check, so this is its sibling: uv naming
/// `no versions of <name>` with no specifier at all is upstream absence.
/// Measured on jobs 5764452/5764453 (`robojudo-pack`): the failure that made
/// the request-wide back-off drop 12 roots was uv saying
/// `Because unitree-sdk2py was not found in the package registry and your
/// project depends on unitree-sdk2py, we can conclude that your project's
/// requirements are unsatisfiable.` -- an absence sentence uv writes in a
/// SECOND shape, with no "no versions of" in it at all. Matching only the
/// first shape classified that root as a manifest finding and told the
/// operator to declare a dependency for a distribution no index carries.
fn report_says_no_versions_of(prose: &str, name: &str) -> bool {
    let name = regex::escape(name);
    let pattern = format!(
        r"(?i)(?:\bno versions? of\s+{name}(?:\[[^\]]*\])?(?:[^A-Za-z0-9._-]|$))|(?:\b{name}(?:\[[^\]]*\])?\s+was not found in the package registry)"
    );
    regex::Regex::new(&pattern)
        .expect("static bare no-such-version regex")
        .is_match(prose)
}

/// p6w. Which injected roots did uv actually blame?
///
/// THE DEFECT THIS EXISTS FOR (boarded p6u-1). The resolve-time back-off had
/// no per-bundle -- let alone per-root -- attribution, so ONE unsatisfiable
/// root made it drop every detected root in the request: 51 of them across
/// three packs in jobs 5764452/5764453, including `etils==1.13.0`, a correctly
/// pinned detection that resolves perfectly well. Dropping 51 detections to
/// learn that at least one is unsatisfiable is not auto-detection.
///
/// uv already answers the question. `format_lock_failure` embeds uv's stderr
/// VERBATIM in the error, and [`uv_conflict_report`] slices uv's own
/// CONCLUSION out of the surrounding `-v` exploration trace -- the same slice
/// p6r made `attribute_conflict` read, for the same reason: a name that
/// appears only in the trace is a candidate uv considered and rejected, not a
/// cause. So attribution here is a lookup of each injected root in uv's
/// conclusion, and a root uv never mentions is never blamed.
///
/// Returns one entry per (bundle, root) uv named. EMPTY is a meaningful
/// answer and the caller must handle it: it means uv's report blamed none of
/// the injected roots, and the honest response is the whole-request back-off
/// with that fact stated, not a guess at which root to drop.
pub fn attribute_auto_imports_failure(
    error_text: &str,
    injected_by_bundle: &BTreeMap<String, Vec<String>>,
) -> Vec<AttributedRootDrop> {
    // MEASURED ON ARM A 5772100, AND IT IS WHY THIS IS NOT JUST
    // `uv_conflict_report(error_text)`. When Pass A fails, the error handed up
    // is Pass A's report AND Pass B's, joined by
    // `PASS_B_BANNER` -- and Pass B's half carries the child's raw DEBUG
    // trace. `uv_conflict_report` anchors on the FIRST `x` and returns
    // everything to the END of the text, so with a Pass B appended its slice
    // swallows that trace. `uv_reason_sentence` then found a "sentence"
    // naming almost every injected root, and the first arm dropped THIRTEEN of
    // robojudo-pack's roots where uv blamed exactly one -- attribution firing
    // like the coarse back-off it replaces, only slower.
    //
    // Two cuts, in this order. Pass A's conclusion is the authority (it is the
    // pass whose roots are under test), so the text is cut at the banner
    // BEFORE the report is sliced; `uv_conflict_report` then removes the trace
    // lines from the slice. Both are needed: the banner cut alone still leaves
    // any trace uv wrote after its own report, and the trace strip alone still
    // leaves Pass B's PROSE.
    //
    // p6aa: the trace strip used to be repeated HERE, because
    // `uv_conflict_report`'s marker branch stripped nothing. It now applies
    // the level-prefix rule on both of its branches (boarded p6z-2), so this
    // caller keeps only the cut that is its own -- the banner.
    // p6z. A `Requires-Dist` PARSE failure can never be attributed to a
    // detection, and this is checked FIRST because the text is full of
    // distribution names that look like accusations. The measured holosoma
    // failure quotes `PyYAML (>=5.1.*)`, and `pyyaml` is one of the 26 roots
    // that request injected -- so the single-mention rule below would have
    // blamed `pyyaml` for a line `omegaconf` published. The clause did not
    // fail because some root was requested; it failed because a distribution
    // shipped metadata retread could not read, and
    // `attribution_failure_detail` says exactly that.
    if requires_dist_parse_failure(error_text).is_some() {
        return Vec::new();
    }
    let primary = error_text
        .split_once(PASS_B_BANNER)
        .map_or(error_text, |(pass_a, _)| pass_a);
    let (_prelude, sliced) = uv_conflict_report(primary);
    let report: &str = sliced.as_ref();
    let prose = flatten_conflict_prose(report);
    let mut out = Vec::new();
    for (bundle, roots) in injected_by_bundle {
        for root in roots {
            let name = root_distribution_name(root);
            if name.is_empty() {
                continue;
            }
            // BOTH SPELLINGS, and this is not cosmetic. Injected roots carry
            // the PEP 503-normalized name (`dm-control`), while uv and
            // retread quote the distribution as the wheel spells it
            // (`dm_control==1.0.45`, job 5764452 line 247282). Searching only
            // the normalized form found `tensorboard` and missed
            // `dm_control` in that very failure -- which left ONE apparent
            // culprit where there were two, and so turned a text that
            // attributes nothing into one that confidently blamed a root.
            let Some(clause) = root_name_spellings(&name)
                .into_iter()
                .find_map(|spelling| uv_reason_sentence(report, &spelling))
            else {
                continue;
            };
            // The remedy is read from the clause uv wrote about THIS root,
            // then from the whole report -- never the other way round, or one
            // root's manylinux ceiling would be pinned on every sibling in the
            // same failure.
            let remedy = if let Some((major, minor)) =
                crate::glibc::extract_manylinux_floor(&clause)
                    .filter(|_| crate::installer::is_platform_tag_conflict(&clause))
            {
                RootDropRemedy::PlatformFact { major, minor }
            } else if root_name_spellings(&name).into_iter().any(|spelling| {
                report_says_no_versions_of(&prose, &spelling)
                    || pinned_version_absent(report, root, &spelling)
            }) {
                RootDropRemedy::UpstreamAbsence
            } else {
                RootDropRemedy::ManifestFinding
            };
            out.push(AttributedRootDrop {
                bundle: bundle.clone(),
                root: root.clone(),
                name,
                clause,
                remedy,
            });
        }
    }
    // NOT EVERY RESOLVE FAILURE IS A UV RESOLUTION FAILURE, and this is where
    // that matters. Measured on jobs 5764452/5764453: of the three
    // request-wide back-offs, only `robojudo-pack`'s came from uv (its report
    // carries the `x` marker). `flashsac-pack`'s was retread's OWN constraint
    // reconciler refusing a mutually unsatisfiable `setuptools`, and
    // `holosoma-pack`'s was a PEP 508 metadata PARSE error -- uv never ran.
    //
    // Those texts still MENTION injected roots, because retread's reconciler
    // lists every requirement's provenance: flashsac's names `dm_control`,
    // `tensorboard` and (through `sapien`) `mani-skill`, none of which is
    // individually unsatisfiable -- the actual contradiction is a declared
    // `FlashRL<=65` against a conda fact `setuptools==84.0.0`, and neither
    // side is a detected root. Dropping the three mentioned roots would spend
    // three full re-resolves to arrive at the same failure.
    //
    // So a mention is only trusted as an ACCUSATION when it came out of uv's
    // own conclusion block, or when the text names exactly one injected root
    // and therefore cannot be pointing anywhere else. Anything else returns
    // empty, and empty means the caller says "attribution named nobody"
    // rather than guessing.
    if !error_text.contains('\u{d7}') && out.len() > 1 {
        // p6z. Before p6w's blanket refusal, ASK THE ARITHMETIC. A non-uv text
        // that mentions several roots is not evidence against any of them --
        // but retread's own reconciler diagnostic is structured, and
        // `reconciler_sole_culprits` decides by removing one carrier's clauses
        // and re-intersecting, not by counting mentions. A conflict that
        // genuinely turns on ONE detection is named; anything else still
        // returns empty, and the caller says so with the carriers named.
        let attributed: Vec<AttributedRootDrop> =
            read_reconciler_conflicts(error_text, injected_by_bundle)
                .into_iter()
                .flat_map(|conflict| {
                    let bundle = conflict.bundle.clone();
                    reconciler_sole_culprits(&conflict)
                        .into_iter()
                        .map(move |(root, clause)| AttributedRootDrop {
                            bundle: bundle.clone(),
                            name: root_distribution_name(&root),
                            root,
                            clause,
                            remedy: RootDropRemedy::ManifestFinding,
                        })
                })
                .collect();
        return attributed;
    }
    out
}

/// p6z. What the fallback row should say when nothing was attributed.
///
/// p6w's fallback said "uv's conflict report named none of the injected
/// roots". For `flashsac-pack` and `holosoma-pack` that sentence was TRUE and
/// USELESS: uv never ran. This names what actually refused -- the reconciler
/// and its carriers, or the distribution whose `Requires-Dist` would not
/// parse -- so a whole-request drop is readable without opening a 137 MB log.
pub fn attribution_failure_detail(
    error_text: &str,
    injected_by_bundle: &BTreeMap<String, Vec<String>>,
) -> Option<String> {
    if let Some(parse_failure) = requires_dist_parse_failure(error_text) {
        return Some(parse_failure);
    }
    let conflicts = read_reconciler_conflicts(error_text, injected_by_bundle);
    let named = conflicts
        .iter()
        .map(ReconcilerConflict::naming_sentence)
        .collect::<Vec<_>>();
    (!named.is_empty()).then(|| named.join(" | "))
}

/// p6z / boarded p6w-1. A `Requires-Dist` line retread's own reader refused,
/// with the distribution that published it when the text carries one.
///
/// The 26 `holosoma-pack` roots were dropped for this text and nothing else:
///
/// ```text
/// computing uv closure for bundle `holosoma-pack`: parsing requirement
/// `PyYAML (>=5.1.*)`: Operator >= cannot be used with a wildcard version
/// specifier
/// ```
///
/// The lenient reader in [`crate::pep508_lenient`] means a line uv accepts no
/// longer reaches here at all. A line uv ALSO refuses still can, and then this
/// is what the row must say.
pub fn requires_dist_parse_failure(error_text: &str) -> Option<String> {
    static PARSE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"parsing (?:extra )?requirement `([^`]+)`: ([^\n]+)")
            .expect("static requires-dist parse-failure regex")
    });
    static OWNER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"reading `Requires-Dist` of wheel `([^`]+)`")
            .expect("static requires-dist owner regex")
    });
    let captures = PARSE.captures(error_text)?;
    let clause = captures.get(1)?.as_str();
    let reason = captures.get(2)?.as_str().trim();
    let owner = OWNER
        .captures(error_text)
        .and_then(|captures| captures.get(1))
        .map(|owner| format!("wheel `{}`", owner.as_str()))
        .unwrap_or_else(|| "an unnamed distribution".to_string());
    Some(format!(
        "a `Requires-Dist` clause could not be parsed: {owner} declares `{clause}` ({reason}). \
         No Lane C detection is its cause; the distribution that published the clause is."
    ))
}

/// p6z / boarded p6w-2. One clause of retread's OWN reconciler conflict, with
/// the distribution that carries it and whether that distribution is a Lane C
/// detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcilerClause {
    /// The distribution that states the clause, as the text spells it, or
    /// empty when the clause comes from a constraint rather than a wheel.
    pub carrier: String,
    /// The version specifier, verbatim (`<=65`, `==84.0.0`, `*`).
    pub spec: String,
    /// The provenance sentence, verbatim, so a row can quote it.
    pub source: String,
    /// The injected root (as injected) this clause's carrier IS, if any.
    pub injected_root: Option<String>,
    /// True when the clause is a LEARNED workspace fact -- what some earlier
    /// solve happened to pick, not operator intent
    /// ([`is_yieldable_advisory_source`]).
    pub learned: bool,
}

/// p6z. Retread's own `requirements are mutually unsatisfiable` failure, read
/// structurally instead of by mention-counting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcilerConflict {
    pub bundle: String,
    /// The package whose requirements do not intersect (`setuptools`).
    pub package: String,
    pub clauses: Vec<ReconcilerClause>,
}

impl ReconcilerConflict {
    /// A sentence naming the carriers, for the row that says nobody was
    /// attributed. p6w's fallback said only "uv's conflict report named none
    /// of the injected roots" -- true, and useless, because the failure was
    /// never uv's. This names the distributions actually in contradiction.
    pub fn naming_sentence(&self) -> String {
        let clauses = self
            .clauses
            .iter()
            .map(|clause| {
                let who = if clause.carrier.is_empty() {
                    clause.source.clone()
                } else {
                    format!("`{}`", clause.carrier)
                };
                let tag = match (clause.injected_root.is_some(), clause.learned) {
                    (true, _) => " [Lane C detection]",
                    (_, true) => " [LEARNED workspace fact, not operator intent]",
                    _ => "",
                };
                format!("`{}` from {who}{tag}", clause.spec)
            })
            .collect::<Vec<_>>()
            .join("; ");
        format!(
            "retread's own constraint reconciler refused `{}` in bundle `{}`: {clauses}",
            self.package, self.bundle
        )
    }
}

/// Carrier of one reconciler clause: `wheel `dm_control==1.0.45` ...`.
fn reconciler_clause_carrier(source: &str) -> String {
    static CARRIER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^wheel `([^`=<>!~\s]+)").expect("static reconciler carrier regex")
    });
    CARRIER
        .captures(source.trim())
        .and_then(|captures| captures.get(1))
        .map(|carrier| carrier.as_str().to_string())
        .unwrap_or_default()
}

/// p6z. Read retread's OWN reconciler conflict out of an error text.
///
/// Reuses [`crate::solve::parse::RegexConflictParser::parse_retread_conflicts`]
/// -- the single structured reader for this diagnostic, which its own doc
/// comment says must not be duplicated -- and adds only the question this lane
/// asks: which clause is carried by an injected Lane C root, and which by a
/// LEARNED workspace fact.
pub fn read_reconciler_conflicts(
    error_text: &str,
    injected_by_bundle: &BTreeMap<String, Vec<String>>,
) -> Vec<ReconcilerConflict> {
    let parser = crate::solve::parse::RegexConflictParser::new();
    parser
        .parse_retread_conflicts(error_text)
        .into_iter()
        .map(|conflict| {
            let injected = injected_by_bundle
                .get(&conflict.bundle)
                .cloned()
                .unwrap_or_default();
            let clauses = conflict
                .requirements
                .iter()
                .map(|requirement| {
                    let carrier = reconciler_clause_carrier(&requirement.source);
                    // Same spelling fold p6w needed: a root is injected as
                    // `dm-control` and quoted by the reconciler as
                    // `dm_control==1.0.45`.
                    let injected_root = (!carrier.is_empty())
                        .then(|| {
                            injected.iter().find(|root| {
                                let name = root_distribution_name(root);
                                root_name_spellings(&name)
                                    .iter()
                                    .any(|spelling| spelling.eq_ignore_ascii_case(&carrier))
                            })
                        })
                        .flatten()
                        .cloned();
                    ReconcilerClause {
                        carrier,
                        spec: requirement.spec.clone(),
                        source: requirement.source.clone(),
                        injected_root,
                        learned: is_learned_advisory_sentence(&requirement.source),
                    }
                })
                .collect();
            ReconcilerConflict {
                bundle: conflict.bundle,
                package: conflict.package,
                clauses,
            }
        })
        .collect()
}

/// p6z. Which injected root, if any, is the SOLE reason a reconciler conflict
/// is unsatisfiable.
///
/// The rule is a measurement, not a mention count. p6w refused to trust a
/// non-uv text that mentioned several roots, and it was right to for the
/// reason it gave -- but "mentioned" was the wrong question. The right one is
/// arithmetic: remove one carrier's clauses and ask whether the rest still
/// fails to intersect. `flashsac-pack` answers NO for every one of its three
/// mentioned roots, because its real contradiction is `FlashRL==0.1.0`'s
/// declared `setuptools<=65` against a LEARNED `setuptools==84.0.0` -- and
/// that is now settled before this point, by the learned-fact yield in
/// `constraint::finalize_impl`. A conflict that reaches here and DOES turn on
/// one detection names it.
fn reconciler_sole_culprits(conflict: &ReconcilerConflict) -> Vec<(String, String)> {
    let parse = |spec: &str| {
        let spec = spec.trim();
        if spec.is_empty() || spec == "*" {
            return Some(uv_pep508::uv_pep440::VersionSpecifiers::empty());
        }
        uv_pep508::uv_pep440::VersionSpecifiers::from_str(spec).ok()
    };
    let mut parsed = Vec::new();
    for clause in &conflict.clauses {
        let Some(specifiers) = parse(&clause.spec) else {
            // A clause this reader cannot parse means the arithmetic below is
            // not decidable, so nothing is blamed.
            return Vec::new();
        };
        parsed.push((clause, specifiers));
    }
    let intersect_all = |skip: Option<usize>| {
        let mut clauses = Vec::new();
        for (index, (_, specifiers)) in parsed.iter().enumerate() {
            if Some(index) == skip {
                continue;
            }
            clauses.extend(specifiers.iter().cloned());
        }
        uv_pep508::uv_pep440::VersionSpecifiers::from_iter(clauses)
    };
    if !crate::constraint::specifiers_unsatisfiable(&intersect_all(None)) {
        return Vec::new();
    }
    let mut culprits = Vec::new();
    for (index, (clause, _)) in parsed.iter().enumerate() {
        let Some(root) = clause.injected_root.as_ref() else {
            continue;
        };
        if !crate::constraint::specifiers_unsatisfiable(&intersect_all(Some(index))) {
            culprits.push((root.clone(), clause.clone()));
        }
    }
    culprits
        .into_iter()
        .map(|(root, clause)| {
            (
                root,
                format!(
                    "retread's constraint reconciler: `{}` {} required by {} is the only clause \\
                     that makes `{}` unsatisfiable in bundle `{}`",
                    conflict.package, clause.spec, clause.source, conflict.package, conflict.bundle
                ),
            )
        })
        .collect()
}

/// `name==version`-shaped root whose exact pin uv says the index cannot serve.
fn pinned_version_absent(report: &str, root: &str, name: &str) -> bool {
    let Some((_, version)) = root.split_once("==") else {
        return false;
    };
    uv_pep508::uv_pep440::Version::from_str(version.trim())
        .is_ok_and(|version| conflict_says_no_such_version(report, name, &version))
}

fn apply_workspace_fact_overrides(req: &mut UvClosureRequest, facts: &[WorkspaceFactOverride]) {
    for fact in facts {
        if req
            .overrides
            .iter()
            .filter_map(|line| override_name(line))
            .any(|name| name == fact.pypi_name)
        {
            continue;
        }
        req.overrides.push(fact.requirement());
    }
}

/// Structured signal that a LEARNED workspace conda fact contradicts a hard
/// requirement stated inside the closure itself.
///
/// F18/F13-turn-2. F13 began feeding the workspace's SOLVED conda versions --
/// transitives included -- to uv as `constraint-dependencies`. Those learned
/// floats are not operator intent: on `sage-isaac-pack` the learned
/// `sympy==1.14.0` (what the sibling envs' last conda solve happened to pick)
/// contradicted `torch==2.5.1+cu124`'s own `Requires-Dist: sympy==1.13.1`, and
/// uv's Pass B died on that contradiction -- masking the healable evdev sdist
/// error Pass A had reported. Same ruling as `8b5178b` made at EMISSION
/// (`a_learned_workspace_conda_fact_cannot_veto_a_bundled_wheels_cap`): a
/// LEARNED fact must YIELD to a hard requirement a wheel in the closure states;
/// a DECLARED fact stays hard and keeps its Rule-3 recovery
/// ([`WorkspaceFactOverrideNeeded`]), which pushes in the opposite direction.
///
/// The contradicting requirement is read from uv's own conflict prose rather
/// than from a pre-injection metadata walk: the requirer is usually NOT a root
/// (`torch` reaches `sage-isaac-pack` only through `torchvision`/`torchaudio`'s
/// pins), so no set of root `Requires-Dist` values can see the collision.
#[derive(Debug, Clone)]
struct LearnedFactYieldNeeded {
    /// Canonical PyPI name whose learned constraint must be dropped.
    pypi_name: String,
    /// The learned version that lost.
    learned_version: String,
    /// Provenance `source` of the advisory constraint that lost, so the
    /// warning names the real producer (learned conda fact vs. a
    /// co-activated sibling pack's resolved pin).
    source: String,
    /// Why the learned fact has to go.
    reason: LearnedFactYieldReason,
    /// uv's own reason sentence for this package, verbatim (box-drawing and
    /// hard wraps flattened). Empty when no sentence names the package.
    uv_reason: String,
    original_error: String,
}

/// Why a LEARNED workspace conda fact must be dropped.
///
/// F13 turn 5 stopped enumerating reasons. Learned facts are ADVISORY, so the
/// yield is triggered by the fact being NAMED in uv's conflict at all -- the
/// variants below only choose the `reason=` label and the extra detail the
/// warning can add. A reason nobody has seen yet (requires-python, an
/// environment marker, a yanked release) lands in [`Self::NamedInConflict`]
/// and yields exactly the same way instead of failing the pack.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LearnedFactYieldReason {
    /// A hard requirement stated inside the closure EXCLUDES the learned
    /// version (F13 turn 2). Carries the requirement verbatim from uv.
    ContradictedBy { upstream_requirement: String },
    /// No index version satisfies the learned fact's PEP 440 translation at
    /// all (F13 turn 4): conda's `tzdata 2026c` translates to `2026rc0`,
    /// which tzdata never published, so uv reports "there is no version of
    /// tzdata==2026rc0" and every dependent becomes unsatisfiable. Carries
    /// conda's own spelling so the warning can name both sides.
    NoSuchVersion { conda_pin: String },
    /// uv named the fact in the conflict for some other reason -- the shape
    /// cert4 hit was `Requires-Python` (`zipp==3.21.0 depends on Python>=3.9`
    /// under a `==3.8.*` request). No detail beyond uv's own sentence, which
    /// [`LearnedFactYieldNeeded::uv_reason`] carries verbatim.
    NamedInConflict,
}

impl LearnedFactYieldReason {
    /// Stable `reason=` label for the yield warning.
    fn label(&self) -> &'static str {
        match self {
            Self::ContradictedBy { .. } => "contradicted-by",
            Self::NoSuchVersion { .. } => "no-such-version",
            Self::NamedInConflict => "named-in-conflict",
        }
    }
}

/// Flatten uv's box-drawn, hard-wrapped conflict prose into one line so a
/// sentence uv split across `│ ` continuations can be matched as written.
fn flatten_conflict_prose(stderr: &str) -> String {
    stderr
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// True when uv's conflict says the index holds NO version matching `name`'s
/// pin -- "there is no version of tzdata==2026rc0", "there are no versions of
/// tzdata", "no versions of tzdata satisfy ==2026rc0". When uv names a
/// specifier, `version` must be inside it, so an unrelated name's
/// no-such-version line never condemns this fact.
fn conflict_says_no_such_version(
    stderr: &str,
    name: &str,
    version: &uv_pep508::uv_pep440::Version,
) -> bool {
    let prose = flatten_conflict_prose(stderr);
    let re = regex::Regex::new(&format!(
        r"(?i)\bno versions? of\s+{}(?:\[[^\]]*\])?(?:\s+satisfy)?\s*((?:===|==|>=|<=|~=|!=|>|<)[0-9][^\s,)`']*(?:,(?:===|==|>=|<=|~=|!=|>|<)[0-9][^\s,)`']*)*)?",
        regex::escape(name)
    ))
    .expect("static no-such-version regex");
    for cap in re.captures_iter(&prose) {
        let whole = cap.get(0).expect("a regex capture always has group 0");
        if prose[whole.end()..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            // Name end boundary: `tzdata` must not read `tzdata-extra`'s line.
            continue;
        }
        let Some(spec) = cap.get(1) else {
            // uv named no specifier: the name itself has no versions.
            return true;
        };
        let spec = spec.as_str().trim_end_matches(['.', ',']);
        if uv_pep508::uv_pep440::VersionSpecifiers::from_str(spec)
            .is_ok_and(|specs| specs.contains(version))
        {
            return true;
        }
    }
    false
}

/// uv's own reason sentence for `name`, verbatim from the conflict prose.
///
/// The prose is box-drawn and hard-wrapped, so it is flattened first
/// ([`flatten_conflict_prose`]) and then split on sentence boundaries -- a
/// period followed by whitespace, which no PEP 440 version or specifier
/// contains. The FIRST sentence that names the package is returned, because
/// uv states the root cause before it propagates it ("Because the requested
/// Python version (==3.8.*) does not satisfy Python>=3.9 and zipp==3.21.0
/// depends on Python>=3.9, we can conclude that zipp==3.21.0 cannot be
/// used."). `None` when no sentence names it.
fn uv_reason_sentence(stderr: &str, name: &str) -> Option<String> {
    // uv's own block markers are sentence boundaries the prose does not
    // otherwise punctuate: `x` opens the summary line and `|->` opens the
    // conflict body, neither preceded by a period, so without this the
    // interpreter banner and the marker line would be glued onto the first
    // real sentence. `|` continuation markers are NOT boundaries.
    let marked = stderr.replace('\u{d7}', ". ").replace('\u{25b6}', ". ");
    let prose = flatten_conflict_prose(&marked);
    let re = regex::Regex::new(&format!(
        r"(?i)(?:^|[^A-Za-z0-9._-]){}(?:[^A-Za-z0-9._-]|$)",
        regex::escape(name)
    ))
    .expect("static package-name regex");
    let mut start = 0usize;
    let bytes = prose.as_bytes();
    for (idx, _) in prose.match_indices(". ") {
        let end = idx + 1;
        let sentence = prose[start..end].trim();
        if !sentence.is_empty() && re.is_match(sentence) {
            return Some(sentence.to_string());
        }
        start = end;
        while start < bytes.len() && bytes[start] == b' ' {
            start += 1;
        }
    }
    let tail = prose[start.min(prose.len())..].trim();
    (!tail.is_empty() && re.is_match(tail)).then(|| tail.to_string())
}

impl std::fmt::Display for LearnedFactYieldNeeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.original_error)
    }
}

impl std::error::Error for LearnedFactYieldNeeded {}

/// Select the first LEARNED workspace conda fact that a hard requirement in
/// uv's conflict prose excludes. DECLARED facts
/// ([`Provenance::WorkspaceCondaFact`]) are never returned -- they are
/// operator intent and keep their own recovery.
fn learned_fact_yield_needed(
    attributions: &[ConflictAttribution],
    original_error: &str,
) -> Option<LearnedFactYieldNeeded> {
    for attribution in attributions {
        if !matches!(
            attribution.conda_source.provenance,
            Provenance::UvConstraint
        ) || !is_yieldable_advisory_source(&attribution.conda_source.source)
        {
            continue;
        }
        let Some((constraint_name, _, learned_version)) =
            exact_requirement_pin(&attribution.conda_source.constraint)
        else {
            continue;
        };
        if constraint_name != canonical_conda_name(&attribution.package) {
            continue;
        }
        // No index version satisfies the fact's own translation: the learned
        // pin is not a contradiction with some other requirement, it is
        // unsatisfiable on its own, and uv reports it as the reason its
        // DEPENDENTS cannot be used (F13 turn 4). Checked before the
        // requirement comparison because the requirement uv names in that
        // shape is the echo of our own constraint, which trivially "contains"
        // the learned version and would leave the fact in place forever.
        let reason = if conflict_says_no_such_version(
            original_error,
            &attribution.package,
            &learned_version,
        ) {
            LearnedFactYieldReason::NoSuchVersion {
                conda_pin: format!(
                    "{}{}",
                    attribution.conda_source.conda_name, attribution.conda_source.conda_version
                ),
            }
        } else if let Some(required) = attribution.required.as_deref()
            && let Ok(upstream) = uv_pep508::uv_pep440::VersionSpecifiers::from_str(required.trim())
            && !upstream.contains(&learned_version)
        {
            // A requirement that EXCLUDES the learned version: name it.
            LearnedFactYieldReason::ContradictedBy {
                upstream_requirement: format!("{}{}", attribution.package, required),
            }
        } else {
            // Anything else uv blamed this learned fact for. It is still only
            // ADVISORY, so it yields under uv's own sentence rather than
            // failing the pack for a reason class nobody enumerated yet.
            LearnedFactYieldReason::NamedInConflict
        };
        return Some(LearnedFactYieldNeeded {
            pypi_name: constraint_name,
            learned_version: learned_version.to_string(),
            source: attribution.conda_source.source.clone(),
            reason,
            uv_reason: uv_reason_sentence(original_error, &attribution.package).unwrap_or_default(),
            original_error: original_error.to_string(),
        });
    }
    None
}

/// Drop every yielded LEARNED constraint line from the request, keeping
/// `auto_route_constraint_indices` aligned with the shortened vector.
///
/// Only lines whose provenance says LEARNED are removed: a declared fact that
/// happens to share the name stays.
fn apply_learned_fact_yields(req: &mut UvClosureRequest, yielded: &BTreeSet<String>) {
    if yielded.is_empty() {
        return;
    }
    let droppable: BTreeSet<String> = yielded
        .iter()
        .filter(|name| {
            req.constraints
                .provenance
                .get(*name)
                .is_some_and(|prov| is_yieldable_advisory_source(&prov.source))
        })
        .cloned()
        .collect();
    if droppable.is_empty() {
        return;
    }
    let mut kept: Vec<String> = Vec::with_capacity(req.constraints.constraints.len());
    let mut remapped: BTreeSet<usize> = BTreeSet::new();
    for (index, line) in req.constraints.constraints.iter().enumerate() {
        let parsed: Result<Requirement, _> = crate::pep508_lenient::parse_requirement_lenient(line);
        let name = parsed
            .ok()
            .map(|parsed| canonical_conda_name(parsed.name.as_ref()));
        if name.is_some_and(|name| droppable.contains(&name)) {
            continue;
        }
        if req
            .constraints
            .auto_route_constraint_indices
            .contains(&index)
        {
            remapped.insert(kept.len());
        }
        kept.push(line.clone());
    }
    req.constraints.constraints = kept;
    req.constraints.auto_route_constraint_indices = remapped;
    req.constraints
        .provenance
        .retain(|name, _| !droppable.contains(name));
}

/// Retry uv closure resolution after dropping a LEARNED workspace conda fact
/// that a hard requirement inside the closure excludes.
///
/// Mirror image of [`with_workspace_fact_overrides`]: that wrapper makes a
/// DECLARED fact win over an upstream pin; this one makes a LEARNED float lose
/// to one. Yielded names are shared across calls so auto-route and sdist-heal
/// relocks see the same constraint set. Progress is monotonic and finite: a
/// retry happens only after a previously unyielded name is recorded.
pub fn with_learned_fact_yields<S>(
    solve: S,
    yielded: std::sync::Arc<std::sync::Mutex<BTreeSet<String>>>,
) -> impl FnMut(UvClosureRequest) -> futures::future::BoxFuture<'static, Result<UvClosure>>
where
    S: FnMut(UvClosureRequest) -> futures::future::BoxFuture<'static, Result<UvClosure>>
        + Send
        + 'static,
{
    let solve = std::sync::Arc::new(std::sync::Mutex::new(solve));
    move |mut req: UvClosureRequest| {
        let solve = std::sync::Arc::clone(&solve);
        let yielded = std::sync::Arc::clone(&yielded);
        {
            let names = yielded.lock().unwrap();
            apply_learned_fact_yields(&mut req, &names);
        }
        let first = {
            let mut locked = solve.lock().unwrap();
            (*locked)(req.clone())
        };
        Box::pin(async move {
            let mut attempt = first;
            loop {
                match attempt.await {
                    Ok(closure) => return Ok(closure),
                    Err(error) => {
                        let needed = match error.downcast::<LearnedFactYieldNeeded>() {
                            Ok(needed) => needed,
                            Err(other) => return Err(other),
                        };
                        let original_error = needed.original_error.clone();
                        let inserted = {
                            let mut names = yielded.lock().unwrap();
                            names.insert(needed.pypi_name.clone())
                        };
                        if !inserted {
                            // Law 9: the recovery gives up here. Say so, and
                            // name the criterion -- a silent give-up in this
                            // arm is indistinguishable from the yield never
                            // having been reached at all, which is exactly the
                            // ambiguity that cost this campaign a night.
                            tracing::warn!(
                                pypi_name = %needed.pypi_name,
                                "uv closure: learned-fact yield EXHAUSTED -- this name was \
                                 already yielded once in this closure and the re-lock failed \
                                 again, so the original error stands"
                            );
                            return Err(anyhow!(original_error));
                        }
                        // One warning for every yield class: the label says
                        // WHICH class matched, `uv_reason` carries uv's own
                        // sentence verbatim so an unenumerated class is still
                        // fully diagnosable from the log alone.
                        let detail = match &needed.reason {
                            LearnedFactYieldReason::ContradictedBy {
                                upstream_requirement,
                            } => format!(
                                " (the closure's hard requirement {upstream_requirement} excludes it)"
                            ),
                            LearnedFactYieldReason::NoSuchVersion { conda_pin } => format!(
                                " (conda spells it {conda_pin}; no PyPI version matches that \
                                 translation)"
                            ),
                            LearnedFactYieldReason::NamedInConflict => String::new(),
                        };
                        let origin = advisory_source_label(&needed.source);
                        tracing::warn!(
                            bundle = %req.bundle,
                            package = %needed.pypi_name,
                            learned = %format!("{}=={}", needed.pypi_name, needed.learned_version),
                            reason = %needed.reason.label(),
                            source = %needed.source,
                            uv_reason = %needed.uv_reason,
                            "{} {}=={} is named in uv's conflict \
                             (reason={}){}; dropping the learned constraint and re-locking. \
                             uv's reason: {}",
                            origin,
                            needed.pypi_name,
                            needed.learned_version,
                            needed.reason.label(),
                            detail,
                            needed.uv_reason,
                        );
                        let mut names = BTreeSet::new();
                        names.insert(needed.pypi_name.clone());
                        apply_learned_fact_yields(&mut req, &names);
                        attempt = {
                            let mut locked = solve.lock().unwrap();
                            (*locked)(req.clone())
                        };
                    }
                }
            }
        })
    }
}

/// Compose Pass A's and Pass B's failure text into one message.
///
/// Law 9: a Pass-B failure that surfaces only Pass A's prose is a failure with
/// no reader -- exactly how the F13 `sympy` contradiction stayed invisible
/// behind a healable evdev error for a whole cert run.
fn both_passes_failed(pass_a: &str, pass_b: &str) -> String {
    format!(
        "{}\n\n{PASS_B_BANNER}\n\n{}\n",
        pass_a.trim_end(),
        pass_b.trim_end(),
    )
}

/// Retry uv closure resolution when a structured Rule-3 signal proves that a
/// transitive upstream exact pin contradicts a precise workspace conda fact.
/// Learned facts are shared across calls so auto-route and sdist-heal relocks
/// always receive the same graph-wide overrides. Progress is monotonic and
/// finite: a retry occurs only after appending one previously unseen fact.
pub fn with_workspace_fact_overrides<S>(
    solve: S,
    learned: std::sync::Arc<std::sync::Mutex<Vec<WorkspaceFactOverride>>>,
) -> impl FnMut(UvClosureRequest) -> futures::future::BoxFuture<'static, Result<UvClosure>>
where
    S: FnMut(UvClosureRequest) -> futures::future::BoxFuture<'static, Result<UvClosure>>
        + Send
        + 'static,
{
    let solve = std::sync::Arc::new(std::sync::Mutex::new(solve));
    move |mut req: UvClosureRequest| {
        let solve = std::sync::Arc::clone(&solve);
        let learned = std::sync::Arc::clone(&learned);
        {
            let facts = learned.lock().unwrap();
            apply_workspace_fact_overrides(&mut req, &facts);
        }
        let first = {
            let mut locked = solve.lock().unwrap();
            (*locked)(req.clone())
        };
        Box::pin(async move {
            let mut attempt = first;
            loop {
                match attempt.await {
                    Ok(mut closure) => {
                        attach_effective_input_requirements(&mut closure, &req)?;
                        return Ok(closure);
                    }
                    Err(error) => {
                        let needed = match error.downcast::<WorkspaceFactOverrideNeeded>() {
                            Ok(needed) => needed,
                            Err(other) => return Err(other),
                        };
                        let original_error = needed.original_error.clone();
                        let name = needed.fact.pypi_name.clone();
                        // An existing manual/drop override is explicit intent;
                        // never stack a second uv override for the same name.
                        if req
                            .overrides
                            .iter()
                            .filter_map(|line| override_name(line))
                            .any(|existing| existing == name)
                        {
                            tracing::warn!(
                                pypi_name = %name,
                                "uv closure: workspace-fact override REFUSED -- an explicit \
                                 manual/drop override for this name is already present and \
                                 hand-written intent is never stacked on; the original error \
                                 stands"
                            );
                            return Err(anyhow!(original_error));
                        }
                        let inserted = {
                            let mut facts = learned.lock().unwrap();
                            if facts.iter().any(|fact| fact.pypi_name == name) {
                                false
                            } else {
                                facts.push(needed.fact.clone());
                                true
                            }
                        };
                        if !inserted {
                            tracing::warn!(
                                pypi_name = %name,
                                "uv closure: workspace-fact override EXHAUSTED -- this fact was \
                                 already applied in this closure and the re-lock failed again, \
                                 so the original error stands"
                            );
                            return Err(anyhow!(original_error));
                        }
                        tracing::info!(
                            bundle = %req.bundle,
                            package = %name,
                            upstream_pin = %needed.upstream_pin,
                            conda_version = %needed.fact.version,
                            "uv closure: replacing upstream exact pin with precise workspace conda fact",
                        );
                        req.overrides.push(needed.fact.requirement());
                        attempt = {
                            let mut locked = solve.lock().unwrap();
                            (*locked)(req.clone())
                        };
                    }
                }
            }
        })
    }
}

/// Render the human-facing failure message: verbatim uv stderr (its
/// conflict prose is good and must not be paraphrased), then the
/// provenance attribution, then the `retread solve` hint.
pub fn format_lock_failure(
    req: &UvClosureRequest,
    stderr: &str,
    attributions: &[ConflictAttribution],
) -> String {
    let mut msg = format!(
        "uv lock failed for bundle `{}` (python {}, {}):\n\n{}\n",
        req.bundle,
        req.python_version,
        req.conda_subdir,
        stderr.trim_end(),
    );
    if attributions.is_empty() {
        msg.push_str(
            "\nno generated conda constraint was named in uv's message; the conflict \
             may be intrinsic to the PyPI requirements.\n",
        );
    } else {
        msg.push_str("\nconflict attribution (conda constraint provenance):\n");
        for a in attributions {
            let required = a
                .required
                .as_deref()
                .map(|r| format!("requires `{}{}`", a.package, r))
                .unwrap_or_else(|| "is named in the conflict".to_string());
            msg.push_str(&format!(
                "  - package `{}` {} but conda pins `{}` (conda package `{}` {}, from {}, env `{}`)\n",
                a.package,
                required,
                a.conflicting_constraint,
                a.conda_source.conda_name,
                a.conda_source.conda_version,
                a.conda_source.source,
                a.conda_source.env,
            ));
        }
    }
    msg.push_str("\nhint: run `retread solve` to widen the offending conda pin.\n");
    msg
}

// ---------------------------------------------------------------------------
// uv subprocess driver
// ---------------------------------------------------------------------------

/// Resolve the uv binary (from `RETREAD_UV` or PATH) and report its
/// version string (e.g. `"0.11.15"`).
pub async fn detect_uv() -> Result<(PathBuf, String)> {
    let bin = std::env::var_os(UV_BIN_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("uv"));
    let out = tokio::process::Command::new(&bin)
        .arg("--version")
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| {
            format!(
                "running `{} --version` — is uv on PATH? (override with ${UV_BIN_ENV})",
                bin.display()
            )
        })?;
    if !out.status.success() {
        bail!("`{} --version` exited with {}", bin.display(), out.status);
    }
    // "uv 0.11.15 (hash date)" -> "0.11.15"
    let stdout = String::from_utf8_lossy(&out.stdout);
    let version = stdout
        .split_whitespace()
        .nth(1)
        .unwrap_or("unknown")
        .to_string();
    Ok((bin, version))
}

/// The uv version this build of retread is validated against.
///
/// A mismatch is a hard error, not a warning: uv's resolver output is an
/// input to the lock, so an unvalidated uv silently changes what we ship.
pub const REQUIRED_UV: &str = "0.12.5";

/// Why the automatic preflight refused to run.
#[derive(Debug)]
pub enum PreflightError {
    /// `RETREAD_UV` (or `uv` on PATH) could not be executed. Carries the path
    /// that was tried, so the message names what it looked for.
    UvMissing(String),
    /// uv ran, but reports a version this build is not validated against.
    UvVersion { want: String, got: String },
    /// The AMBIENT [`PYTHON_HASH_SEED_ENV`] is absent, or carries a value other
    /// than [`REPRODUCIBLE_PYTHON_HASH_SEED`].
    ///
    /// DET-1-4-1 (job 6001140, node1802) is why this is a refusal rather than
    /// something the backend repairs for itself. That job locked the same
    /// manifest three times on the same node with THIS binary: two arms with
    /// `PYTHONHASHSEED=0` exported into the shell that launched pixi, one with
    /// it unset. The two seeded arms' `gym` 0.26.2 `requires_dist` block came
    /// back BYTE-IDENTICAL (42 rows, `cmp` rc=0, raw diff 0); the unseeded arm
    /// differed from each of them by 28 raw lines with a SORTED diff of 0 — a
    /// pure reordering, no package moved.
    ///
    /// [`apply_reproducible_python_hash_seed`] was already on all three of this
    /// backend's own doors when that job ran, and the block moved anyway: the
    /// process that builds `gym`'s metadata is an IN-PROCESS PEP 517 child of
    /// the pixi FRONTEND, spawned by pixi's embedded uv, which this backend
    /// never execs and therefore cannot pin. The only channel that reaches it
    /// is the environment pixi itself was launched with. So the backend cannot
    /// fix this; it can only DETECT it — and it is the one component pixi is
    /// guaranteed to invoke, which makes it the right detector.
    PythonHashSeed { got: Option<String> },
}

impl std::fmt::Display for PreflightError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PreflightError::UvMissing(tried) => write!(
                f,
                "preflight: uv not usable at `{tried}`\n  \
                 looked for: ${UV_BIN_ENV} (unset -> `uv` on PATH)",
            ),
            PreflightError::UvVersion { want, got } => write!(
                f,
                "preflight: uv version mismatch\n  \
                 wanted: {want}\n  \
                 got:    {got}",
            ),
            PreflightError::PythonHashSeed { got } => write!(
                f,
                "preflight: ${PYTHON_HASH_SEED_ENV} must be \
                 `{REPRODUCIBLE_PYTHON_HASH_SEED}` in the environment that \
                 launched pixi\n  \
                 wanted: {REPRODUCIBLE_PYTHON_HASH_SEED}\n  \
                 got:    {got}\n  \
                 why:    pixi's own embedded uv prepares sdist metadata in an \
                 in-process PEP 517 child that this backend never execs, so an \
                 unpinned seed reorders `requires_dist` lines of a lock whose \
                 resolution did not move by one package (DET-1-4-1, job \
                 6001140: 28 raw lines moved, sorted diff 0).\n  \
                 fix:    export {PYTHON_HASH_SEED_ENV}={REPRODUCIBLE_PYTHON_HASH_SEED} \
                 in the shell that launches pixi (the production wrapper does \
                 this; read the value with `retread {ENV_SEED_VERB}`).",
                got = match got {
                    Some(value) => format!("`{value}`"),
                    None => "<absent from the environment>".to_string(),
                },
            ),
        }
    }
}

impl PreflightError {
    /// Distinguishable exit codes so a caller can branch without parsing text.
    pub fn exit_code(&self) -> i32 {
        match self {
            PreflightError::UvMissing(_) => 10,
            PreflightError::UvVersion { .. } => 11,
            PreflightError::PythonHashSeed { .. } => 12,
        }
    }
}

/// The argv verb that prints [`REPRODUCIBLE_PYTHON_HASH_SEED`] on stdout.
///
/// It exists so the ONE authority for the value stays this crate: a shell
/// cannot read a Rust constant, so the wrapper that must export the seed asks
/// the binary for it instead of carrying a second copy of the literal that
/// could drift from this one.
pub const ENV_SEED_VERB: &str = "env-seed";

/// Refuse when the AMBIENT hash seed is not the reproducible one.
///
/// Reads this process's own environment, which is the environment pixi handed
/// down — see [`PreflightError::PythonHashSeed`] for why that is the thing
/// worth checking and why the backend cannot repair it itself.
///
/// There is deliberately NO opt-out, for the reason [`preflight_uv`] states:
/// an escape hatch reintroduces exactly the silent misconfiguration this
/// exists to remove.
pub fn check_ambient_python_hash_seed() -> std::result::Result<(), PreflightError> {
    check_ambient_python_hash_seed_value(std::env::var_os(PYTHON_HASH_SEED_ENV))
}

/// The decision half of [`check_ambient_python_hash_seed`], split out so a test
/// can drive every case without mutating the process environment.
fn check_ambient_python_hash_seed_value(
    value: Option<OsString>,
) -> std::result::Result<(), PreflightError> {
    match value {
        Some(value) if value == OsStr::new(REPRODUCIBLE_PYTHON_HASH_SEED) => Ok(()),
        Some(value) => Err(PreflightError::PythonHashSeed {
            got: Some(value.to_string_lossy().into_owned()),
        }),
        None => Err(PreflightError::PythonHashSeed { got: None }),
    }
}

/// THE production preflight: the ambient hash seed, then uv.
///
/// Deliberately a COMPOSITION rather than two checks stuffed into
/// [`preflight_uv`], and DET-1-5's own gate (job 6007909) is why. Folding the
/// seed check into `preflight_uv` made that function refuse for a reason its
/// name does not describe, and two tests written to exercise uv detection --
/// `preflight_uv_rejects_wrong_version` and `preflight_uv_reports_missing_binary`
/// -- started failing on the seed instead, because a test process has no
/// `PYTHONHASHSEED` either. They were right and the change was wrong: a
/// function that answers "is uv usable" must keep answering exactly that, or
/// every caller and every test of it silently changes meaning.
///
/// The seed goes FIRST here, and it costs no exec: a mis-launched pixi is
/// cheaper to refuse than a mis-configured uv, and the seed decides lock BYTES
/// rather than whether the run can proceed at all -- which is the failure that
/// survives to a comparison hours later and voids it.
pub async fn preflight() -> std::result::Result<(PathBuf, String), PreflightError> {
    check_ambient_python_hash_seed()?;
    preflight_uv().await
}

/// Validate this process's own environment before doing any work.
///
/// Runs on EVERY invocation. It is one `uv --version` exec (milliseconds), and
/// there is deliberately no environment variable to skip it: an escape hatch
/// reintroduces exactly the silent misconfiguration this exists to remove.
pub async fn preflight_uv() -> std::result::Result<(PathBuf, String), PreflightError> {
    let tried = std::env::var_os(UV_BIN_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("uv"));
    let (bin, got) = detect_uv()
        .await
        .map_err(|_| PreflightError::UvMissing(tried.display().to_string()))?;
    if got != REQUIRED_UV {
        return Err(PreflightError::UvVersion {
            want: REQUIRED_UV.to_string(),
            got,
        });
    }
    Ok((bin, got))
}

#[cfg(test)]
mod preflight_tests {
    use super::*;

    struct UvEnvGuard(Option<OsString>);

    impl UvEnvGuard {
        fn set(path: &Path) -> Self {
            let prior = std::env::var_os(UV_BIN_ENV);
            // SAFETY: TEST_ASYNC_ENV_MUTEX serializes environment mutation.
            unsafe { std::env::set_var(UV_BIN_ENV, path) };
            Self(prior)
        }
    }

    impl Drop for UvEnvGuard {
        fn drop(&mut self) {
            // SAFETY: TEST_ASYNC_ENV_MUTEX remains held while this guard drops.
            unsafe {
                match &self.0 {
                    Some(value) => std::env::set_var(UV_BIN_ENV, value),
                    None => std::env::remove_var(UV_BIN_ENV),
                }
            }
        }
    }

    /// Drives the AMBIENT seed the way `UvEnvGuard` drives `RETREAD_UV`.
    struct SeedEnvGuard(Option<OsString>);

    impl SeedEnvGuard {
        fn clear() -> Self {
            let prior = std::env::var_os(PYTHON_HASH_SEED_ENV);
            // SAFETY: TEST_ASYNC_ENV_MUTEX serializes environment mutation.
            unsafe { std::env::remove_var(PYTHON_HASH_SEED_ENV) };
            Self(prior)
        }

        fn set(value: &str) -> Self {
            let prior = std::env::var_os(PYTHON_HASH_SEED_ENV);
            // SAFETY: TEST_ASYNC_ENV_MUTEX serializes environment mutation.
            unsafe { std::env::set_var(PYTHON_HASH_SEED_ENV, value) };
            Self(prior)
        }
    }

    impl Drop for SeedEnvGuard {
        fn drop(&mut self) {
            // SAFETY: TEST_ASYNC_ENV_MUTEX remains held while this guard drops.
            unsafe {
                match &self.0 {
                    Some(value) => std::env::set_var(PYTHON_HASH_SEED_ENV, value),
                    None => std::env::remove_var(PYTHON_HASH_SEED_ENV),
                }
            }
        }
    }

    // DET-1-5: the COMPOSITION, and the ordering inside it. These are what make
    // the split from `preflight_uv` a design rather than a dodge -- the two
    // tests above keep asserting that `preflight_uv` answers "is uv usable",
    // and these two assert that `preflight` additionally refuses a bad ambient
    // seed, and refuses it FIRST.

    #[tokio::test]
    async fn preflight_refuses_an_absent_seed_before_it_looks_at_uv() {
        let _lock = crate::TEST_ASYNC_ENV_MUTEX.lock().await;
        let _seed = SeedEnvGuard::clear();
        // Point RETREAD_UV at something that cannot possibly execute, so that
        // reaching the uv half AT ALL would produce UvMissing(10). Getting
        // PythonHashSeed(12) back is therefore positive evidence of order, not
        // merely of presence.
        let _env = UvEnvGuard::set(Path::new("/nonexistent/uv-that-cannot-run"));
        let err = preflight()
            .await
            .expect_err("an absent ambient seed must refuse the production preflight");
        assert_eq!(
            err.exit_code(),
            12,
            "the seed is checked BEFORE uv; a 10 here means the order regressed",
        );
        assert!(
            matches!(err, PreflightError::PythonHashSeed { got: None }),
            "and it refuses for the seed, naming it as absent",
        );
    }

    #[tokio::test]
    async fn preflight_passes_the_seed_gate_and_then_reaches_uv() {
        let _lock = crate::TEST_ASYNC_ENV_MUTEX.lock().await;
        let _seed = SeedEnvGuard::set(REPRODUCIBLE_PYTHON_HASH_SEED);
        let _env = UvEnvGuard::set(Path::new("/nonexistent/uv-that-cannot-run"));
        let err = preflight()
            .await
            .expect_err("uv is still unusable, so this must fail -- on UV, not on the seed");
        assert_eq!(
            err.exit_code(),
            10,
            "with the seed pinned the gate opens and the uv half is what refuses",
        );
    }

    #[cfg(unix)]
    fn version_script(version: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let script = std::env::temp_dir().join(format!(
            "retread-preflight-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&script, format!("#!/bin/sh\necho 'uv {version}'\n")).unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();
        script
    }

    #[tokio::test]
    async fn preflight_uv_reports_missing_binary() {
        let _lock = crate::TEST_ASYNC_ENV_MUTEX.lock().await;
        let ghost = std::env::temp_dir().join(format!(
            "retread-missing-uv-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _env = UvEnvGuard::set(&ghost);
        let err = preflight_uv().await.expect_err("missing uv must fail");
        assert_eq!(err.exit_code(), 10, "missing uv is exit 10: {err}");
        let rendered = err.to_string();
        assert!(
            rendered.contains(&ghost.display().to_string()),
            "message must name the path it tried, got: {rendered}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preflight_uv_rejects_wrong_version() {
        let _lock = crate::TEST_ASYNC_ENV_MUTEX.lock().await;
        let script = version_script("0.11.15");
        let _env = UvEnvGuard::set(&script);
        let err = preflight_uv().await.expect_err("wrong uv version must fail");
        assert_eq!(err.exit_code(), 11, "wrong version is exit 11");
        let rendered = err.to_string();
        assert!(rendered.contains(REQUIRED_UV), "must print wanted: {rendered}");
        assert!(rendered.contains("0.11.15"), "must print got: {rendered}");
        let _ = std::fs::remove_file(script);
    }
}

#[cfg(unix)]
struct ClosureUvProcessGroupGuard {
    pgid: nix::unistd::Pid,
    armed: bool,
}

#[cfg(unix)]
impl ClosureUvProcessGroupGuard {
    fn new(pgid: u32) -> Result<Self> {
        let pgid = i32::try_from(pgid).context("uv process id exceeds Unix pid_t range")?;
        Ok(Self {
            pgid: nix::unistd::Pid::from_raw(pgid),
            armed: true,
        })
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for ClosureUvProcessGroupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        match nix::sys::signal::killpg(self.pgid, nix::sys::signal::Signal::SIGKILL) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
            Err(error) => tracing::warn!(
                pgid = self.pgid.as_raw(),
                error = %error,
                "failed to kill cancelled uv closure process group",
            ),
        }
    }
}

/// Whether retread instruments the uv child it is about to spawn.
///
/// `Traced` is what production uses: the child gets a verbosity flag and a
/// `RUST_LOG` filter of its own, so its resolver and registry decisions
/// arrive on retread's log with retread's timestamps. `Bare` spawns the
/// program exactly as asked and is for fixtures that are not uv (a shell
/// script would choke on uv's flags). Both stream stderr.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UvChildTracing {
    Traced,
    Bare,
}

/// Env var uv reads for its own tracing filter.
pub const UV_CHILD_LOG_ENV: &str = "RUST_LOG";

/// Verbosity flag retread passes a traced uv child.
///
/// Global, so it precedes the subcommand.
pub const UV_CHILD_VERBOSITY_FLAG: &str = "-v";

/// Filter retread stamps on a traced uv child when the caller declared none.
///
/// Measured on uv 0.12.5 over a three-package closure (`uv lock`, cold
/// cache): with this filter the child prints 24 stderr rows carrying both
/// halves of the question the 497 s `isaac-pack-latest` closure could not
/// answer — the resolver's decisions (`Adding direct dependency`,
/// `Searching for a compatible version of`, `Selecting:`, `Tried N
/// versions`) and the registry traffic that separates FETCHING from
/// THINKING (`No cache entry for`, `Sending fresh GET request for`). The
/// same run with `-vv` and no filter prints 108 rows of TRACE, so retread
/// never asks for that. uv honours `RUST_LOG` over the template its own
/// verbosity flag builds, so `-v` only decides what a child sees if this
/// filter is ever emptied.
pub const UV_CHILD_LOG_DEFAULT: &str = "uv_resolver=debug,uv_client=debug,uv_distribution=debug";

/// Bounds on what retread echoes from one child's stderr. The CAPTURED copy
/// the conflict parser reads is never bounded — only the echo is, so a uv
/// that prints a hundred megabytes cannot drown the backend log, and the
/// child is never blocked either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UvChildStreamCaps {
    /// Longest single line copied onto retread's log, in bytes.
    line_bytes: usize,
    /// Most lines echoed per call; past it the echo stops and the dropped
    /// count is logged once.
    lines: usize,
}

impl UvChildStreamCaps {
    /// uv can print a whole resolution error as one line, and a `-v` closure
    /// of the isaac shape printed tens of thousands of rows, so the budget
    /// is set well above a healthy run and only fires on a runaway.
    const DEFAULT: Self = Self {
        line_bytes: 2_000,
        lines: 200_000,
    };
}

/// Bytes of the child's final stderr line kept on the bench row.
const UV_CHILD_LAST_LINE_BYTES: usize = 200;

/// The `RUST_LOG` a traced uv child runs with: the caller's when they
/// declared a non-empty one, otherwise [`UV_CHILD_LOG_DEFAULT`].
fn uv_child_log_filter(inherited: Option<OsString>) -> OsString {
    inherited
        .filter(|declared| !declared.is_empty())
        .unwrap_or_else(|| OsString::from(UV_CHILD_LOG_DEFAULT))
}

/// Truncate `line` to `cap` bytes on a char boundary, naming what was cut.
fn clamp_child_log_line(line: &str, cap: usize) -> std::borrow::Cow<'_, str> {
    if line.len() <= cap {
        return std::borrow::Cow::Borrowed(line);
    }
    let mut end = cap;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    let dropped = line.len() - end;
    std::borrow::Cow::Owned(format!("{}… [+{dropped} bytes]", &line[..end]))
}

fn build_uv_closure_command(
    uv_bin: &Path,
    args: &[String],
    project_dir: &Path,
    uv_cache_dir: &Path,
    tracing_mode: UvChildTracing,
) -> tokio::process::Command {
    build_uv_closure_command_with(
        uv_bin,
        args,
        project_dir,
        uv_cache_dir,
        tracing_mode,
        std::env::var_os(UV_CHILD_LOG_ENV),
    )
}

fn build_uv_closure_command_with(
    uv_bin: &Path,
    args: &[String],
    project_dir: &Path,
    uv_cache_dir: &Path,
    tracing_mode: UvChildTracing,
    inherited_log: Option<OsString>,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(uv_bin);
    if tracing_mode == UvChildTracing::Traced {
        // uv's verbosity flag is global, so it goes before the subcommand
        // `args` opens with.
        command.arg(UV_CHILD_VERBOSITY_FLAG);
    }
    command
        .args(args)
        .current_dir(project_dir)
        .env("UV_CACHE_DIR", uv_cache_dir)
        .env("UV_NO_CONFIG", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if tracing_mode == UvChildTracing::Traced {
        command.env(UV_CHILD_LOG_ENV, uv_child_log_filter(inherited_log));
    }
    // Siblings share `uv_cache_dir`; without a budget of our own, uv's 300 s
    // default aborts the lock whenever a cold sdist build outlasts it.
    apply_uv_lock_budget(&mut command);
    // This is the child that prints `Preparing metadata for: <name>`: it runs
    // the PEP 517 backend of every sdist in the resolution, and the order that
    // backend emits requires-dist in is what reaches `pixi.lock` unaltered.
    apply_reproducible_python_hash_seed(&mut command);
    #[cfg(unix)]
    command.process_group(0);
    command
}

/// What one child's stderr pump produced.
struct UvChildStderr {
    /// Every byte the child wrote, unmodified — this is what the conflict
    /// parser and the `retread-conflict.json` record read.
    captured: Vec<u8>,
    /// Lines echoed onto retread's log.
    streamed: usize,
    /// Lines the budget dropped from the echo (never from `captured`).
    suppressed: usize,
    /// First [`UV_CHILD_LAST_LINE_BYTES`] bytes of the last non-blank line.
    last_line: String,
}

/// Spawn one uv child, echoing its stderr line by line onto retread's log as
/// it arrives.
///
/// uv's own output carries no timestamps, so collecting it at exit — what
/// this did before — could say WHAT a call did and never WHEN. A single
/// `isaac-pack-latest` closure call that took 499.2 s produced not one
/// datable row anywhere (LANE-SPEED-LOG 2026-09-03, job 5656622); each line
/// now lands as a `debug` event stamped by retread's subscriber.
async fn run_uv_closure_command(
    uv_bin: &Path,
    args: &[String],
    project_dir: &Path,
    uv_cache_dir: &Path,
    tracing_mode: UvChildTracing,
    bundle: &str,
) -> Result<std::process::Output> {
    run_uv_closure_command_with_caps(
        uv_bin,
        args,
        project_dir,
        uv_cache_dir,
        tracing_mode,
        bundle,
        UvChildStreamCaps::DEFAULT,
    )
    .await
}

async fn run_uv_closure_command_with_caps(
    uv_bin: &Path,
    args: &[String],
    project_dir: &Path,
    uv_cache_dir: &Path,
    tracing_mode: UvChildTracing,
    bundle: &str,
    caps: UvChildStreamCaps,
) -> Result<std::process::Output> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};

    let started = std::time::Instant::now();
    let mut command =
        build_uv_closure_command(uv_bin, args, project_dir, uv_cache_dir, tracing_mode);
    let mut child = command
        .spawn()
        .with_context(|| format!("spawning `{} {}`", uv_bin.display(), args.join(" ")))?;
    let pid = child
        .id()
        .context("spawned uv closure process has no operating-system pid")?;
    #[cfg(unix)]
    let mut process_group = ClosureUvProcessGroupGuard::new(pid)?;

    let mut stdout_pipe = child
        .stdout
        .take()
        .context("spawned uv closure process has no stdout pipe")?;
    let stderr_pipe = child
        .stderr
        .take()
        .context("spawned uv closure process has no stderr pipe")?;

    // Both pipes are drained CONCURRENTLY with the child running: a child
    // that fills either kernel buffer while we wait on the other deadlocks.
    let read_stdout = async move {
        let mut buffer = Vec::new();
        stdout_pipe.read_to_end(&mut buffer).await.map(|_| buffer)
    };
    let prefix = format!("uv[bundle={bundle} pid={pid}]");
    let pump_stderr = async move {
        let mut reader = tokio::io::BufReader::new(stderr_pipe);
        let mut pumped = UvChildStderr {
            captured: Vec::new(),
            streamed: 0,
            suppressed: 0,
            last_line: String::new(),
        };
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line).await? == 0 {
                break;
            }
            pumped.captured.extend_from_slice(&line);
            let text = String::from_utf8_lossy(&line);
            let text = text.trim_end_matches(['\n', '\r']);
            if text.is_empty() {
                continue;
            }
            pumped.last_line = clamp_child_log_line(text, UV_CHILD_LAST_LINE_BYTES).into_owned();
            if pumped.streamed < caps.lines {
                pumped.streamed += 1;
                tracing::debug!("{prefix}: {}", clamp_child_log_line(text, caps.line_bytes));
            } else {
                pumped.suppressed += 1;
            }
        }
        Ok::<UvChildStderr, std::io::Error>(pumped)
    };
    let (stdout, stderr) = tokio::join!(read_stdout, pump_stderr);
    let stdout = stdout.with_context(|| {
        format!(
            "reading stdout of `{} {}`",
            uv_bin.display(),
            args.join(" ")
        )
    })?;
    let stderr = stderr.with_context(|| {
        format!(
            "reading stderr of `{} {}`",
            uv_bin.display(),
            args.join(" ")
        )
    })?;
    let status = child
        .wait()
        .await
        .with_context(|| format!("waiting for `{} {}`", uv_bin.display(), args.join(" ")))?;
    #[cfg(unix)]
    process_group.disarm();

    if stderr.suppressed > 0 {
        tracing::warn!(
            bundle = %bundle,
            pid,
            suppressed = stderr.suppressed,
            budget = caps.lines,
            "uv closure: child stderr echo hit its per-call budget; the captured \
             text is still complete",
        );
    }
    tracing::info!(
        bundle = %bundle,
        pid,
        elapsed_ms = started.elapsed().as_millis() as u64,
        lines = stderr.streamed + stderr.suppressed,
        streamed = stderr.streamed,
        suppressed = stderr.suppressed,
        exit_code = status.code().unwrap_or(-1),
        last_stderr = %stderr.last_line,
        "bench: uv_closure_child",
    );

    Ok(std::process::Output {
        status,
        stdout,
        stderr: stderr.captured,
    })
}

/// Warn (do NOT error) when the uv on PATH differs from a previously
/// recorded version (spec §2.5's hard pin is deferred; milestone 1 warns).
pub fn warn_on_uv_version_skew(current: &str, recorded: Option<&str>) {
    match recorded {
        Some(rec) if rec != current => tracing::warn!(
            current = %current,
            recorded = %rec,
            "uv version differs from the lock-recorded version; the closure may \
             not reproduce byte-identically. Consider aligning uv with the \
             version pixi embeds.",
        ),
        _ => {}
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ClosureMeta {
    #[serde(default)]
    schema: String,
    #[serde(default)]
    resolution_target: String,
    uv_version: String,
    /// Fingerprint of every resolution input uv itself cannot see in the
    /// project files: the CLI flag vector (indexes, --no-build,
    /// index-strategy) plus the synthesized pyproject and the uv version.
    /// A pre-existing `uv.lock` is only reused when this matches -- uv's
    /// own lock-freshness check validates against the pyproject TEXT, so
    /// a lock produced by an older backend (different flags, or a run
    /// where `[tool.uv]` was ignored under UV_NO_CONFIG) passes uv's
    /// check while pinning packages to the wrong index (e.g. isaacsim to
    /// pypi.org's stub sdist instead of pypi.nvidia.com's wheels).
    #[serde(default)]
    inputs_fingerprint: String,
}

/// Hex sha256 over the resolution inputs recorded in [`ClosureMeta`].
///
/// `export_args` joined (issue #10 perf): the fingerprint now also gates the
/// full-skip reuse path (fingerprint match -> re-parse the previously
/// exported pylock, NO uv invocation at all), and the pylock's content
/// depends on the `--no-emit-package` export set -- a shrunk exclusion list
/// must invalidate, or the reused pylock would be missing a package that
/// should now be emitted (the parse-time exclude filter can only REMOVE
/// packages from a superset, never restore absent ones).
fn closure_inputs_fingerprint_with_built_sources(
    pyproject: &str,
    lock_args: &[String],
    export_args: &[String],
    uv_version: &str,
    resolution_target: &str,
    built_source_fingerprint: &str,
) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(pyproject.as_bytes());
    for arg in lock_args {
        h.update([0u8]);
        h.update(arg.as_bytes());
    }
    h.update([1u8]);
    for arg in export_args {
        h.update([0u8]);
        h.update(arg.as_bytes());
    }
    h.update([0u8]);
    h.update(uv_version.as_bytes());
    h.update([2u8]);
    h.update(resolution_target.as_bytes());
    h.update([3u8]);
    h.update(built_source_fingerprint.as_bytes());
    format!("{:x}", h.finalize())
}

#[cfg(test)]
fn closure_inputs_fingerprint(
    pyproject: &str,
    lock_args: &[String],
    export_args: &[String],
    uv_version: &str,
    resolution_target: &str,
) -> String {
    closure_inputs_fingerprint_with_built_sources(
        pyproject,
        lock_args,
        export_args,
        uv_version,
        resolution_target,
        "",
    )
}

const CLOSURE_CACHE_SCHEMA: &str = "retread-uv-closure-v3";
const META_FILE: &str = "retread-closure.meta.json";
// uv requires the export filename to match `pylock.*.toml`.
const PYLOCK_FILE: &str = "pylock.retread.toml";
const PROVENANCE_FILE: &str = "constraints.provenance.json";
const CONFLICT_FILE: &str = "retread-conflict.json";
/// Pass-B (sdist/prerelease detection) conflict record, written beside
/// [`CONFLICT_FILE`] so a Pass-B failure has a reader (Law 9).
const PASS_B_CONFLICT_FILE: &str = "retread-passb-conflict.json";
/// The joiner between Pass A's failure and Pass B's in one error. Named
/// because `attribute_auto_imports_failure` must CUT on it: everything after
/// it is a second pass's text, trace included, and uv's report slice would
/// otherwise run straight through it (arm 5772100).
const PASS_B_BANNER: &str = "--- uv closure pass B (sdist/prerelease detection) also failed ---";
static CLOSURE_META_TMP_SEQUENCE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

struct ClosureProjectLock(std::fs::File);

impl Drop for ClosureProjectLock {
    fn drop(&mut self) {
        if let Err(error) = fs4::fs_std::FileExt::unlock(&self.0) {
            tracing::warn!(error = %error, "failed to unlock uv closure project");
        }
    }
}

fn resolution_project_dir(base: &Path, target: &ResolutionTarget) -> PathBuf {
    base.join("v3").join(target.resolution_identity())
}

fn artifact_uv_cache_dir(base: &Path, target: &ResolutionTarget) -> PathBuf {
    base.join("v3").join(target.artifact_cache_identity())
}

// ── THE BACKEND'S uv CACHE ROOT HAS TO BE SAYABLE (N27-RETREAD-71) ───────────
//
// MEASURED, MERGE-B36 relock 2 (job 6069286). The sdist-metadata harvester was
// taught in HARVEST-1 to read the BACKEND's uv cache as a second stream, and it
// took that cache to be `$UV_CACHE_DIR` -- the variable the relock template
// exports and pixi's embedded uv honours. The backend does not use it. This
// function's `base` comes from `handler`'s `cache_dir.join("uv-cache")`, and
// `cache_dir` is `RETREAD_CACHE_DIR` (or, when fast-tmp judges that root slow,
// `fast.ns.retread_cache_dir()`), so relock 2's backend built under
//   .../g/fast-tmp/retread-glvov/<ns>/job-6069286/caches/retread/uv-cache/v3/<id>
// while the harvester scanned `.../certMDG-6069286/uv-overlay` and printed
//   ### SDIST-META HARVEST-STREAM stream=backend ... scanned=0 reason=no-sdists-v9-pypi
// for two dists it had watched uv prepare in the same log. A reader with no
// writer: the stream was declared, read, and pointed at a directory this
// process never touches.
//
// NOTHING IN THE ENVIRONMENT CAN TELL A HARNESS THAT PATH. It is composed here,
// per resolution target, from a base the backend may itself have redirected --
// the harness that spawned us cannot derive it, and a second derivation in
// shell would be exactly the stale reader this campaign keeps paying for. So
// the writer says it, once per target, in a row, and the harvester's
// `--backend-cache` comes from these rows.
//
// The announce and the path are ONE call on purpose: a wrapper that returns the
// directory it just named cannot drift from it. Announcing the BASE, or the
// `resolution_identity` sibling namespace, are both invisible to the eye (two
// 64-hex names under one `v3/`) and both fatal to a harvester that scans what
// the row says. `announced_backend_uv_cache_root_is_the_directory_uv_is_given`
// is the guard for both.
pub(crate) const BACKEND_UV_CACHE_ROOT_MESSAGE: &str = "uv closure: backend uv cache root";

/// The single producer of the row's SHAPE. The harvester takes everything after
/// the last `cache_root=` to end of row, so the path is the final field and
/// nothing may be appended after it.
pub(crate) fn backend_uv_cache_root_row(
    bundle: &str,
    target_identity: &str,
    cache_root: &Path,
) -> String {
    format!(
        "{BACKEND_UV_CACHE_ROOT_MESSAGE} bundle={bundle} target={target_identity} cache_root={}",
        cache_root.display()
    )
}

/// [`artifact_uv_cache_dir`] plus the row that names what it returned.
fn announced_artifact_uv_cache_dir(
    base: &Path,
    target: &ResolutionTarget,
    bundle: &str,
) -> PathBuf {
    let dir = artifact_uv_cache_dir(base, target);
    tracing::info!(
        "{}",
        backend_uv_cache_root_row(bundle, &target.artifact_cache_identity(), &dir)
    );
    dir
}

async fn acquire_closure_project_lock(project_dir: &Path) -> Result<ClosureProjectLock> {
    let parent = project_dir
        .parent()
        .ok_or_else(|| anyhow!("uv project has no parent: {}", project_dir.display()))?;
    tokio::fs::create_dir_all(parent)
        .await
        .with_context(|| format!("creating uv project namespace {}", parent.display()))?;
    let name = project_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("uv project has no UTF-8 name"))?;
    let lock_path = parent.join(format!(".{name}.lock"));
    tokio::task::spawn_blocking(move || {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("opening uv project lock {}", lock_path.display()))?;
        fs4::fs_std::FileExt::lock_exclusive(&file)
            .with_context(|| format!("locking uv project {}", lock_path.display()))?;
        Ok(ClosureProjectLock(file))
    })
    .await
    .context("uv project lock task panicked")?
}

fn invalidate_cached_closure(project_dir: &Path) -> Result<()> {
    let mut first_error = None;
    for filename in ["uv.lock", PYLOCK_FILE, META_FILE] {
        let path = project_dir.join(filename);
        if let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            let error = anyhow::Error::new(error).context(format!(
                "removing invalid uv closure cache file {}",
                path.display()
            ));
            tracing::warn!(path = %path.display(), error = %format!("{error:#}"), "could not remove invalid uv closure cache file");
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn write_closure_meta_atomic(path: &Path, meta: &ClosureMeta) -> Result<()> {
    let json = serde_json::to_vec_pretty(meta).context("serializing uv closure metadata")?;
    let sequence = CLOSURE_META_TMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temporary = path.with_file_name(format!(
        ".{}.{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(META_FILE),
        std::process::id(),
        sequence,
    ));
    std::fs::write(&temporary, json)
        .with_context(|| format!("writing uv closure metadata {}", temporary.display()))?;
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error)
            .with_context(|| format!("publishing uv closure metadata {}", path.display()));
    }
    Ok(())
}

/// The self-heal facts learned during a heal cycle -- workspace-fact
/// overrides, routed sdist-only packages, sdist-built wheels, and transitive
/// prerelease pins. Persisting these next to the uv project and re-injecting
/// them on the next run's FIRST Pass A is what makes a cold rerun converge in
/// a single lock: the synthesized pyproject already carries the
/// overrides/pins/path-sources that made the previous run's heal succeed, so
/// Pass A resolves immediately AND the resulting pyproject text matches the
/// fingerprint recorded in
/// [`ClosureMeta`] -- so uv's own lock-freshness check reuses the healed
/// `uv.lock` instead of re-resolving the whole closure from scratch (issue
/// #10 perf: the fingerprint could never match before, because the meta was
/// written for the pinned pyproject while the next run's Pass A started
/// pinless).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HealFacts {
    /// Hash of the resolution-relevant inputs the facts were learned under
    /// (see [`heal_facts_stamp`]). Facts are ONLY replayed when the current
    /// run's stamp matches: they are injected pre-solve as first-party
    /// explicit pins / path sources / routing constraints, so replaying them
    /// under a changed manifest or routing config would force stale pins
    /// into a graph they no longer belong to (phantom pins for removed
    /// deps, wedged version bumps, ignored keep-pypi/route-policy edits).
    /// Files written by older binaries deserialize with an empty stamp and
    /// are discarded (one extra heal, never a stale replay).
    #[serde(default)]
    pub stamp: String,
    /// Graph-wide overrides learned from exact upstream pins that contradicted
    /// precise workspace-solved conda facts. Ordered by discovery so warm
    /// replay emits byte-identical pyproject text.
    #[serde(default)]
    pub workspace_overrides: Vec<WorkspaceFactOverride>,
    #[serde(default)]
    pub routed: Vec<AutoRoutedPackage>,
    #[serde(default)]
    pub built: Vec<BuiltSdistWheel>,
    #[serde(default)]
    pub prereleased: Vec<PrereleasePin>,
}

impl HealFacts {
    pub fn is_empty(&self) -> bool {
        self.workspace_overrides.is_empty()
            && self.routed.is_empty()
            && self.built.is_empty()
            && self.prereleased.is_empty()
    }
}

const HEAL_FACTS_STAMP_SCHEMA: &str = "v4-prelock-owned-provider";

/// Hex sha256 over every input that decides whether persisted heal facts
/// are still VALID to replay: the request's roots/constraints/overrides/
/// exclusions/indexes (manifest-derived resolution inputs), the routing
/// policy knobs (`route-policy`, `route-include`, `keep-pypi`,
/// `force-conda`, `name-map`, protected roots), AND the `sdist-build`
/// policy. Any change to any of these must discard the facts (cold
/// re-heal) rather than replay them.
///
/// `sdist_build_policy` is in the stamp because it selects the Pass-B
/// relaxation ([`LockRelaxations::pass_b_for`]): under `auto` the heal may
/// build (and persist) sdist wheels that `never` would refuse, so a facts
/// file learned under one policy can carry built-wheel / route facts that
/// are invalid to replay under the other. Without it, flipping the policy
/// between runs could replay a stale facts file as if still valid.
///
/// Deliberately EXCLUDES per-round mutable state (`explicit_pins`,
/// `built_wheel_sources`, learned workspace overrides, auto-route constraints
/// applied by [`apply_auto_route`]) -- the stamp must be computed from the
/// BASE request, before any facts/heal state is injected, and stay stable
/// across fixpoint rounds. Also excludes `workspace_conda_versions` (populated
/// later in the phase and not a fact-validity input).
pub fn heal_facts_stamp(
    req: &UvClosureRequest,
    opts: &AutoRouteOptions,
    sdist_build_policy: crate::config::SdistBuildPolicy,
) -> String {
    let normalized_version = normalized_python_minor(&req.python_version)
        .expect("heal_facts_stamp requires numeric MAJOR.MINOR[.PATCH]")
        .version();
    let target = ResolutionTarget::for_subdir(&normalized_version, &req.conda_subdir);
    heal_facts_stamp_for_target(req, opts, sdist_build_policy, &target)
}

/// Target-explicit form used by the production resolution pipeline. The same
/// immutable target that selects the uv project and wheel cache also owns the
/// persisted-facts namespace and fingerprint.
pub(crate) fn heal_facts_stamp_for_target(
    req: &UvClosureRequest,
    opts: &AutoRouteOptions,
    sdist_build_policy: crate::config::SdistBuildPolicy,
    target: &ResolutionTarget,
) -> String {
    heal_facts_stamp_for_target_and_backend_version(
        req,
        opts,
        sdist_build_policy,
        target,
        env!("CARGO_PKG_VERSION"),
    )
}

fn heal_facts_stamp_for_target_and_backend_version(
    req: &UvClosureRequest,
    opts: &AutoRouteOptions,
    sdist_build_policy: crate::config::SdistBuildPolicy,
    target: &ResolutionTarget,
    backend_version: &str,
) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let mut field = |tag: &str, vals: &mut dyn Iterator<Item = &str>| {
        h.update(tag.as_bytes());
        h.update([0xffu8]);
        for v in vals {
            h.update(v.as_bytes());
            h.update([0u8]);
        }
    };
    field("schema", &mut std::iter::once(HEAL_FACTS_STAMP_SCHEMA));
    // Route/co-solve semantics are backend behavior, not manifest input.
    // Scoping replay to the exact Retread version prevents an upgrade from
    // re-injecting decisions made before a new validator existed, while
    // preserving the single-lock warm path for repeated runs of one version.
    field("backend-version", &mut std::iter::once(backend_version));
    let normalized_python = target.python_identity();
    let resolution_target = target.resolution_identity();
    field("python", &mut std::iter::once(normalized_python.as_str()));
    field(
        "resolution-target",
        &mut std::iter::once(resolution_target.as_str()),
    );
    field("deps", &mut req.dependencies.iter().map(String::as_str));
    let dependency_provenance: Vec<String> = req
        .dependency_provenance
        .iter()
        .map(|(name, provenance)| format!("{name}={provenance:?}"))
        .collect();
    field(
        "dependency-provenance",
        &mut dependency_provenance.iter().map(String::as_str),
    );
    field(
        "constraints",
        &mut req.constraints.constraints.iter().map(String::as_str),
    );
    field("overrides", &mut req.overrides.iter().map(String::as_str));
    field(
        "no-emit",
        &mut req.no_emit_packages.iter().map(String::as_str),
    );
    let workspace_owned: Vec<String> = req
        .workspace_owned
        .providers
        .iter()
        .map(|(name, provider)| match provider {
            WorkspaceOwnedProvider::WorkspacePypi => {
                format!("{}=workspace-pypi", name.as_str())
            }
            WorkspaceOwnedProvider::WorkspaceConda {
                conda_name,
                version,
                provenance,
            } => format!(
                "{}=workspace-conda:{}=={}:{provenance:?}",
                name.as_str(),
                conda_name.as_spec(),
                version
            ),
        })
        .collect();
    field(
        "prelock-owned",
        &mut workspace_owned.iter().map(String::as_str),
    );
    field("indexes", &mut req.index_urls.iter().map(String::as_str));
    let policy = format!("{:?}|enabled={}", opts.route_policy, opts.enabled);
    field("route-policy", &mut std::iter::once(policy.as_str()));
    field(
        "route-include",
        &mut opts.route_include.iter().map(String::as_str),
    );
    field("keep-pypi", &mut opts.keep_pypi.iter().map(String::as_str));
    field(
        "force-conda",
        &mut opts.force_conda.iter().map(String::as_str),
    );
    let name_map: Vec<String> = opts
        .name_map
        .iter()
        .map(|(k, v)| format!("{}={v}", k.as_str()))
        .collect();
    field("name-map", &mut name_map.iter().map(String::as_str));
    field("protected", &mut opts.protected.iter().map(String::as_str));
    field(
        "workspace-facts",
        &mut std::iter::once(opts.workspace_fact_fingerprint.as_str()),
    );
    let anchors: Vec<String> = opts
        .abi_anchor_pins
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    field("abi-anchors", &mut anchors.iter().map(String::as_str));
    let sdist_build = format!("{sdist_build_policy:?}");
    field("sdist-build", &mut std::iter::once(sdist_build.as_str()));
    format!("{:x}", h.finalize())
}

/// Absolute path of the persisted heal-facts file for a target.
///
/// Stored under `<cache_dir>/retread-heal-facts/`, a SIBLING of
/// `<cache_dir>/uv-projects/` -- deliberately OUTSIDE the uv project so it
/// survives "delete the uv-projects state" (the operation that forces a
/// cold re-resolve). That survival is the whole point: after wiping the
/// uv.lock, the persisted facts still seed the first Pass A so it converges
/// in a single lock (issue #10 perf, item 3b). Keyed identically to the uv
/// project dir (bundle + python minor + subdir) so each target has its own.
pub fn heal_facts_path(
    cache_dir: &Path,
    bundle: &str,
    python_version: &str,
    subdir: &str,
) -> PathBuf {
    let normalized = normalized_python_minor(python_version)
        .expect("heal_facts_path requires numeric MAJOR.MINOR[.PATCH]")
        .version();
    let target = ResolutionTarget::for_subdir(&normalized, subdir);
    heal_facts_path_for_target(cache_dir, bundle, &target)
}

pub(crate) fn heal_facts_path_for_target(
    cache_dir: &Path,
    bundle: &str,
    target: &ResolutionTarget,
) -> PathBuf {
    cache_dir
        .join("retread-heal-facts")
        .join("v3")
        .join(canonical_conda_name(bundle))
        .join(format!("{}.json", target.resolution_identity()))
}

/// Load persisted heal facts from `path`, dropping any built-wheel entry
/// whose store path no longer exists (the content-addressed wheel store is
/// durable, but a pruned cache must fall back to a rebuild rather than feed
/// uv a `[tool.uv.sources]` path that 404s). Missing/corrupt file -> empty
/// facts (cold start).
///
/// `expected_stamp` (from [`heal_facts_stamp`] over the CURRENT run's base
/// request + routing options) gates replay: a mismatch means the manifest
/// or routing config changed since the facts were learned, and the whole
/// file is discarded -- replaying pins/routes learned under a different
/// manifest state can phantom-pin removed deps or wedge version bumps.
pub fn load_heal_facts(path: &Path, expected_stamp: &str) -> HealFacts {
    let Ok(text) = std::fs::read_to_string(path) else {
        return HealFacts::default();
    };
    let mut facts: HealFacts = match serde_json::from_str(&text) {
        Ok(f) => f,
        Err(e) => {
            tracing::debug!(path = %path.display(), error = %e, "heal facts: unreadable, ignoring");
            return HealFacts::default();
        }
    };
    if facts.stamp != expected_stamp {
        tracing::info!(
            path = %path.display(),
            "heal facts: resolution inputs (manifest/routing config) changed \
             since the facts were learned; discarding for a fresh heal",
        );
        return HealFacts::default();
    }
    facts.built.retain(|w| {
        let present = w.wheel_path.exists();
        if !present {
            tracing::info!(
                pkg = %w.pypi_name,
                path = %w.wheel_path.display(),
                "heal facts: built wheel missing from store; dropping (will rebuild if needed)",
            );
        }
        present
    });
    facts
}

pub(crate) async fn load_heal_facts_for_target(
    path: &Path,
    expected_stamp: &str,
    target: &ResolutionTarget,
) -> Result<HealFacts> {
    let path = path.to_path_buf();
    let expected_stamp = expected_stamp.to_string();
    let target = target.clone();
    tokio::task::spawn_blocking(move || {
        let mut facts = load_heal_facts(&path, &expected_stamp);
        facts.built.retain(|wheel| {
            let expected = crate::source_build::ExpectedWheel::exact(
                wheel.pypi_name.clone(),
                wheel.version.clone(),
            );
            match crate::source_build::validate_existing_wheel_for_target(
                &wheel.wheel_path,
                &target,
                Some(&expected),
            ) {
                Ok(actual_sha256) if actual_sha256.eq_ignore_ascii_case(&wheel.sha256) => true,
                Ok(actual_sha256) => {
                    tracing::warn!(
                        pkg = %wheel.pypi_name,
                        path = %wheel.wheel_path.display(),
                        expected = %wheel.sha256,
                        actual = %actual_sha256,
                        "heal facts: persisted built wheel hash changed; dropping without deleting store data",
                    );
                    false
                }
                Err(error) => {
                    tracing::warn!(
                        pkg = %wheel.pypi_name,
                        path = %wheel.wheel_path.display(),
                        error = %format!("{error:#}"),
                        "heal facts: persisted built wheel failed identity/target/integrity validation; dropping without deleting caller/store data",
                    );
                    false
                }
            }
        });
        facts
    })
    .await
    .context("heal-facts wheel validation task panicked")
}

/// Persist heal facts atomically (temp + rename) to `path` (see
/// [`heal_facts_path`]). Best-effort: a write failure only costs the reuse
/// optimization on the next run, never correctness. Writing empty facts
/// removes any stale file so a pack that stopped needing a heal doesn't keep
/// injecting dead pins.
pub fn save_heal_facts(path: &Path, facts: &HealFacts) {
    if facts.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    let Ok(json) = serde_json::to_string_pretty(facts) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Tmp name keeps the full destination filename (bundle + python +
    // subdir) and adds pid + per-process sequence, so concurrent writers --
    // even for DIFFERENT targets in the same directory -- can never promote
    // each other's torn temp file.
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = path.with_file_name(format!(
        "{}.{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("heal-facts.json"),
        std::process::id(),
        TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    ));
    if std::fs::write(&tmp, json.as_bytes()).is_ok() && std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// The relaxations Pass B may apply over Pass A when `uv lock` fails.
/// SINGLE-SOURCED so the Pass A and Pass B argument vectors can only
/// differ by these known bits: any new restrictive flag added to
/// [`build_lock_args`] appears in BOTH passes automatically (guarded by
/// `pass_a_and_pass_b_differ_only_by_known_relaxations`), closing the
/// stderr-regex whack-a-mole that issue #10 kept re-opening.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LockRelaxations {
    /// Allow uv to build sdists (drop `--no-build`) so sdist-only
    /// transitive deps can resolve. Gated by `sdist-build` policy.
    allow_sdist_build: bool,
    /// `--prerelease` policy value.
    prerelease: &'static str,
}

impl LockRelaxations {
    /// Pass A: retread's normal restrictions -- no sdist builds (retread's
    /// source_build path owns builds), pre-releases only when strictly
    /// necessary or explicitly first-party.
    const PASS_A: Self = Self {
        allow_sdist_build: false,
        prerelease: "if-necessary-or-explicit",
    };
    /// Pass B under `sdist-build = "auto"`: relax BOTH the build gate and
    /// the prerelease policy in one retry.
    const PASS_B_AUTO: Self = Self {
        allow_sdist_build: true,
        prerelease: "allow",
    };
    /// Pass B under `sdist-build = "never"`: prerelease relaxation ONLY
    /// (build policy is orthogonal; `--no-build` stays, so sdist-only
    /// packages still can't resolve -- only transitive-prerelease healing
    /// works under Never).
    const PASS_B_NEVER: Self = Self {
        allow_sdist_build: false,
        prerelease: "allow",
    };

    /// Pass B relaxations appropriate for the pack's build policy.
    fn pass_b_for(policy: crate::config::SdistBuildPolicy, native_target: bool) -> Self {
        if !native_target {
            // uv may inspect/build sdists during relaxed resolution. A foreign
            // target must retain `--no-build`; only the prerelease policy may
            // relax because source-build ownership remains target-native.
            return Self::PASS_B_NEVER;
        }
        match policy {
            crate::config::SdistBuildPolicy::Auto => Self::PASS_B_AUTO,
            crate::config::SdistBuildPolicy::Never => Self::PASS_B_NEVER,
        }
    }
}

const WORKSPACE_PROVIDER_DIR: &str = ".retread-workspace-providers";

/// Directory (under the closure project) holding the metadata-only
/// stand-ins that `[tool.uv.sources]` points at.
///
/// The wheels retread hands uv as path sources are its OWN built/fetched
/// artifacts, and some of them are enormous: on the canonical manifest
/// `isaac-pack-latest` carries 7.85 GB across three `isaacsim*` extscache
/// wheels. uv reads every byte of a path source before it starts solving
/// (it hashes the archive for `uv.lock` and unpacks it into its own
/// cache), which on NFS measured 524.3 s of a 526.6 s child span in job
/// 5697519 -- a window in which uv emits no row at any verbosity, because
/// it is I/O, not resolution.
///
/// uv only ever needs the DIST-INFO out of those bytes: name, version,
/// `Requires-Dist`, `Requires-Python`, `Provides-Extra`. The hash and the
/// path it records for a local source are dropped on the way back in --
/// [`parse_pylock_closure`] treats any `directory`/`vcs`/`archive` package
/// as "pin only, no index wheel" and retread merges the real built wheel
/// separately. So the resolver input and the resolver output are both
/// satisfied by a wheel that carries the source's `.dist-info/` verbatim
/// and nothing else.
const BUILT_SOURCE_STUB_DIR: &str = ".retread-built-source-stubs";

/// One materialized stand-in, for the bench row and the guards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BuiltSourceStub {
    /// Canonical requested name of the built-wheel source.
    pub(crate) name: String,
    /// The real wheel retread validated and will merge.
    pub(crate) source: PathBuf,
    /// The metadata-only wheel handed to uv, same PEP 427 filename.
    pub(crate) stub: PathBuf,
    pub(crate) source_bytes: u64,
    pub(crate) stub_bytes: u64,
}

/// Copy `source`'s `*.dist-info/` members into a metadata-only wheel under
/// `stub_dir`, keeping the source's exact PEP 427 filename.
///
/// Only the ZIP central directory and the dist-info members are read, so
/// the cost is independent of the wheel's size. `RECORD` is regenerated
/// over exactly the members that survive, so the stub is a self-consistent
/// wheel rather than one advertising payload it does not carry.
fn write_built_source_stub_wheel(stub_dir: &Path, source: &Path) -> Result<PathBuf> {
    use std::io::{Read, Write};

    let filename = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("built-wheel source path has no UTF-8 filename"))?;
    let destination = stub_dir.join(filename);
    if destination.is_file() {
        return Ok(destination);
    }
    static TEMP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temporary = stub_dir.join(format!(
        ".{filename}.{}.{}.tmp",
        std::process::id(),
        TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    ));
    let result = (|| -> Result<()> {
        let reader = std::fs::File::open(source)
            .with_context(|| format!("opening built-wheel source {}", source.display()))?;
        let mut archive = zip::ZipArchive::new(std::io::BufReader::new(reader))
            .with_context(|| format!("reading ZIP index of {}", source.display()))?;
        let members: Vec<String> = archive
            .file_names()
            .filter(|name| is_dist_info_member(name))
            .map(str::to_string)
            .collect();
        if members.is_empty() {
            bail!(
                "built-wheel source {} carries no `.dist-info/` member to stand in for",
                source.display()
            );
        }
        let mut dist_info_dirs: BTreeSet<&str> = BTreeSet::new();
        for name in &members {
            if let Some((dir, _)) = name.split_once('/') {
                dist_info_dirs.insert(dir);
            }
        }
        if dist_info_dirs.len() != 1 {
            bail!(
                "built-wheel source {} carries {} `.dist-info/` directories; expected exactly one",
                source.display(),
                dist_info_dirs.len(),
            );
        }
        let dist_info = (*dist_info_dirs.iter().next().expect("one dir")).to_string();
        let record_path = format!("{dist_info}/RECORD");

        let file = std::fs::File::create(&temporary)
            .with_context(|| format!("creating built-source stub `{filename}`"))?;
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .last_modified_time(zip::DateTime::default());
        let mut record = String::new();
        for name in &members {
            if *name == record_path {
                // Regenerated below over the members that survive.
                continue;
            }
            let mut member = archive
                .by_name(name)
                .with_context(|| format!("reading `{name}` from {}", source.display()))?;
            if member.is_dir() {
                continue;
            }
            let mut bytes = Vec::with_capacity(member.size() as usize);
            member
                .read_to_end(&mut bytes)
                .with_context(|| format!("decompressing `{name}` from {}", source.display()))?;
            drop(member);
            zip.start_file(name.clone(), options)?;
            zip.write_all(&bytes)?;
            record.push_str(&format!(
                "{name},sha256={},{}\n",
                crate::wheel_inject::sha256_base64_urlsafe_nopad(&bytes),
                bytes.len(),
            ));
        }
        record.push_str(&format!("{record_path},,\n"));
        zip.start_file(record_path, options)?;
        zip.write_all(record.as_bytes())?;
        let file = zip.finish()?;
        file.sync_all()?;
        if destination.is_file() {
            std::fs::remove_file(&temporary)?;
        } else {
            std::fs::rename(&temporary, &destination).with_context(|| {
                format!("publishing built-source stub `{filename}` atomically")
            })?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map(|()| destination)
}

/// A wheel member that belongs to the distribution's `.dist-info/`.
fn is_dist_info_member(name: &str) -> bool {
    match name.split_once('/') {
        Some((dir, rest)) => dir.ends_with(".dist-info") && !rest.is_empty(),
        None => false,
    }
}

/// Build the request uv actually sees: identical to `req` except that every
/// `[tool.uv.sources]` path points at a metadata-only stand-in.
///
/// Returns `None` when there is nothing to stand in for, so the emitted
/// project is byte-identical to the pre-stub one for every bundle without
/// built-wheel sources. `req` itself is never mutated: validation, the
/// built-source fingerprint, conflict attribution and the wheel merge all
/// keep the real paths.
pub(crate) fn built_wheel_source_stub_request(
    req: &UvClosureRequest,
    project_dir: &Path,
) -> Result<Option<(UvClosureRequest, Vec<BuiltSourceStub>)>> {
    if req.built_wheel_sources.is_empty() {
        return Ok(None);
    }
    let stub_dir = project_dir.join(BUILT_SOURCE_STUB_DIR);
    std::fs::create_dir_all(&stub_dir)
        .with_context(|| format!("creating built-source stub dir {}", stub_dir.display()))?;
    let mut stubbed = req.clone();
    let mut report = Vec::new();
    let mut sources = BTreeMap::new();
    for (name, source) in &req.built_wheel_sources {
        let stub = write_built_source_stub_wheel(&stub_dir, source)?;
        report.push(BuiltSourceStub {
            name: canonical_conda_name(name),
            source: source.clone(),
            stub: stub.clone(),
            source_bytes: std::fs::metadata(source).map(|m| m.len()).unwrap_or(0),
            stub_bytes: std::fs::metadata(&stub).map(|m| m.len()).unwrap_or(0),
        });
        sources.insert(name.clone(), stub);
    }
    stubbed.built_wheel_sources = sources;
    Ok(Some((stubbed, report)))
}


fn write_workspace_provider_wheel(
    provider_dir: &Path,
    pypi_name: &PypiKey,
    version: &str,
) -> Result<()> {
    use std::io::Write;

    let wheel_dist = pypi_name.as_str().replace('-', "_");
    let wheel_version = version.replace('-', "_");
    let filename = format!("{wheel_dist}-{wheel_version}-py3-none-any.whl");
    let destination = provider_dir.join(&filename);
    if destination.is_file() {
        return Ok(());
    }
    static TEMP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temporary = provider_dir.join(format!(
        ".{filename}.{}.{}.tmp",
        std::process::id(),
        TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    ));
    let result = (|| -> Result<()> {
        let dist_info = format!("{wheel_dist}-{wheel_version}.dist-info");
        let metadata_path = format!("{dist_info}/METADATA");
        let wheel_path = format!("{dist_info}/WHEEL");
        let record_path = format!("{dist_info}/RECORD");
        let metadata = format!(
            "Metadata-Version: 2.3\nName: {}\nVersion: {version}\n\n",
            pypi_name.as_str()
        );
        let wheel = "Wheel-Version: 1.0\nGenerator: pixi-build-retread\n\
                     Root-Is-Purelib: true\nTag: py3-none-any\n";
        let record = format!(
            "{metadata_path},sha256={},{}\n\
             {wheel_path},sha256={},{}\n\
             {record_path},,\n",
            crate::wheel_inject::sha256_base64_urlsafe_nopad(metadata.as_bytes()),
            metadata.len(),
            crate::wheel_inject::sha256_base64_urlsafe_nopad(wheel.as_bytes()),
            wheel.len(),
        );
        let file = std::fs::File::create(&temporary)
            .with_context(|| format!("creating workspace provider wheel `{filename}`"))?;
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .last_modified_time(zip::DateTime::default());
        zip.start_file(metadata_path, options)?;
        zip.write_all(metadata.as_bytes())?;
        zip.start_file(wheel_path, options)?;
        zip.write_all(wheel.as_bytes())?;
        zip.start_file(record_path, options)?;
        zip.write_all(record.as_bytes())?;
        let file = zip.finish()?;
        file.sync_all()?;
        if destination.is_file() {
            std::fs::remove_file(&temporary)?;
        } else {
            std::fs::rename(&temporary, &destination).with_context(|| {
                format!("publishing workspace provider wheel `{filename}` atomically")
            })?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Materialize deterministic minimal wheels for the exact conda-selected
/// versions in the pre-lock ownership plan. They are resolver inputs only;
/// `--no-emit-package` keeps them out of the exported wheel closure.
fn materialize_workspace_owned_providers(
    req: &UvClosureRequest,
    project_dir: &Path,
) -> Result<Option<PathBuf>> {
    use sha2::{Digest, Sha256};

    let providers: Vec<(&PypiKey, String)> = req
        .workspace_owned
        .conda_providers()
        .map(|(pypi_name, _conda_name, version, _provenance)| {
            uv_pep508::uv_pep440::Version::from_str(version)
                .map(|version| (pypi_name, version.to_string()))
                .with_context(|| {
                    format!(
                        "parsing workspace-owned provider version `{version}` for `{}`",
                        pypi_name.as_str()
                    )
                })
        })
        .collect::<Result<_>>()?;
    if providers.is_empty() {
        return Ok(None);
    }
    let mut digest = Sha256::new();
    for (pypi_name, version) in &providers {
        digest.update(pypi_name.as_str().as_bytes());
        digest.update([0]);
        digest.update(version.as_bytes());
        digest.update([0xff]);
    }
    // A plan-addressed directory is immutable once published. Concurrent
    // backend processes can resolve the same project without one deleting
    // another process's active --find-links input.
    let provider_dir = project_dir
        .join(WORKSPACE_PROVIDER_DIR)
        .join(format!("{:x}", digest.finalize()));
    std::fs::create_dir_all(&provider_dir)
        .with_context(|| format!("creating workspace provider dir {}", provider_dir.display()))?;
    for (pypi_name, version) in providers {
        write_workspace_provider_wheel(&provider_dir, pypi_name, &version)?;
    }
    Ok(Some(provider_dir))
}

/// Synthesize the closure project's `pyproject.toml` and write it.
///
/// THE ONLY production path from a request to the file uv reads, so what it
/// does with `[tool.uv.sources]` is observable by a guard without spawning uv.
///
/// uv reads every byte of a path-source wheel before it can start solving, and
/// retread's built/fetched sources reach multi-gigabyte sizes on NFS
/// (`isaac-pack-latest` carries 7.85 GB; job 5697519 measured 524.3 s of a
/// 526.6 s child span in that read alone). So the file names a
/// `.dist-info`-only stand-in per source instead: same PEP 427 filename, same
/// METADATA bytes, and the archive path + hash uv records for a local source
/// are dropped on the way back in by [`parse_pylock_closure`]. `req` keeps the
/// real paths for validation, conflict attribution and the wheel merge.
fn write_closure_pyproject(
    req: &UvClosureRequest,
    project_dir: &Path,
) -> Result<(String, Option<Vec<BuiltSourceStub>>)> {
    let stub_started = std::time::Instant::now();
    let stubbed = built_wheel_source_stub_request(req, project_dir)?;
    if let Some((_, report)) = stubbed.as_ref() {
        let source_bytes: u64 = report.iter().map(|stub| stub.source_bytes).sum();
        let stub_bytes: u64 = report.iter().map(|stub| stub.stub_bytes).sum();
        tracing::info!(
            bundle = %req.bundle,
            sources = report.len(),
            source_bytes,
            stub_bytes,
            elapsed_ms = stub_started.elapsed().as_millis() as u64,
            "bench: built_source_stubs",
        );
    }
    let uv_facing_req = stubbed.as_ref().map_or(req, |(stubbed, _)| stubbed);
    let pyproject_text = synthesize_pyproject(uv_facing_req);
    std::fs::write(project_dir.join("pyproject.toml"), &pyproject_text)
        .context("writing synthesized pyproject.toml")?;
    Ok((pyproject_text, stubbed.map(|(_, report)| report)))
}

/// Assemble the `uv lock` argument vector. COMMON args are single-sourced
/// here; only the [`LockRelaxations`]-controlled bits (`--no-build`
/// presence and the `--prerelease` value) vary between Pass A and Pass B.
///
/// CRITICAL: uv runs with `UV_NO_CONFIG=1` to isolate the resolve from
/// user-level uv.toml, which on uv 0.11.x ALSO strips config-file-class
/// keys (`no-build`, `index-strategy`, `prerelease`, `[[tool.uv.index]]`)
/// from the synthesized pyproject's `[tool.uv]` table -- so every such
/// setting is passed here as a CLI flag, which `UV_NO_CONFIG` never
/// touches. Without the index flags uv falls back to pypi.org alone (where
/// e.g. `isaacsim` is only a stub sdist) and the closure exports zero
/// wheels.
fn build_lock_args(
    project_dir: &Path,
    python_version: &str,
    index_urls: &[String],
    workspace_provider_dir: Option<&Path>,
    offline: bool,
    relax: LockRelaxations,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "lock".into(),
        "--project".into(),
        project_dir.to_string_lossy().into_owned(),
        "--python".into(),
        python_version.to_string(),
        "--no-progress".into(),
        "--color".into(),
        "never".into(),
    ];
    // Relaxation-controlled: `--no-build` is a DENY flag, present only when
    // sdist builds are NOT allowed.
    if !relax.allow_sdist_build {
        args.push("--no-build".into());
    }
    args.push("--index-strategy".into());
    args.push("unsafe-best-match".into());
    // Relaxation-controlled: the `--prerelease` VALUE differs.
    args.push("--prerelease".into());
    args.push(relax.prerelease.into());
    for url in index_urls {
        args.push("--index".into());
        args.push(url.clone());
    }
    if let Some(provider_dir) = workspace_provider_dir {
        args.push("--find-links".into());
        args.push(provider_dir.to_string_lossy().into_owned());
    }
    if offline {
        args.push("--offline".into());
    }
    args
}

/// Assemble the `uv export` argument vector (single-sourced so the green
/// path and the Pass-B offender-detection export stay identical).
fn build_export_args(
    project_dir: &Path,
    no_emit_packages: &[String],
    offline: bool,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "export".into(),
        "--project".into(),
        project_dir.to_string_lossy().into_owned(),
        "--format".into(),
        "pylock.toml".into(),
        "--frozen".into(),
        "--no-emit-project".into(),
        "--no-annotate".into(),
        "--no-progress".into(),
        "--color".into(),
        "never".into(),
        "--output-file".into(),
        PYLOCK_FILE.into(),
    ];
    for name in no_emit_packages {
        args.push("--no-emit-package".into());
        args.push(canonical_conda_name(name));
    }
    if offline {
        args.push("--offline".into());
    }
    args
}

/// Parse the complete package adjacency retained in `uv.lock`.
///
/// This deliberately reads the lock rather than the exported pylock: uv's
/// export omits routed/no-emit nodes, while the lock still records the
/// dependency path through those nodes.
pub(crate) fn parse_uv_dependency_graph(
    uv_lock: &str,
    target: &MarkerEnvironment,
) -> Result<UvDependencyGraph> {
    let document: toml::Value =
        toml::from_str(uv_lock).context("parsing uv.lock dependency graph")?;
    let packages = document
        .get("package")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| anyhow!("uv.lock: missing [[package]] array"))?;
    let mut graph = UvDependencyGraph::default();
    let mut packages_by_name = BTreeMap::new();
    let mut requested_extras: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for package in packages {
        let raw_parent = package
            .get("name")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| anyhow!("uv.lock: package missing `name`"))?;
        let parent = canonical_conda_name(raw_parent);
        let version = package
            .get("version")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| anyhow!("uv.lock: package `{raw_parent}` missing `version`"))?;
        if !package_resolution_active(package, raw_parent, version, target)? {
            continue;
        }
        if let Some(previous_version) = graph
            .selected_versions
            .insert(parent.clone(), version.to_string())
        {
            bail!(
                "uv.lock: canonical package `{parent}` has multiple package records \
                 (`{previous_version}` and `{version}`); version/source/marker-forked \
                 dependency adjacency is ambiguous"
            );
        }
        packages_by_name.insert(parent.clone(), package);

        for dependency in package
            .get("dependencies")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some((child, extras)) = active_uv_dependency(dependency, raw_parent, target)?
            else {
                continue;
            };
            graph.edges.insert(UvDependencyEdge {
                parent: parent.clone(),
                child: child.clone(),
            });
            requested_extras.entry(child).or_default().extend(extras);
        }
    }

    // uv records activated child extras on the parent dependency entry, while
    // the extra's edges live under the child's `[package.optional-dependencies]`.
    // Follow only explicitly requested extras and target-active entries.
    // Newly activated entries can request further extras, so process a
    // deterministic work queue to a fixed point.
    let mut pending_extras: BTreeSet<(String, String)> = requested_extras
        .into_iter()
        .flat_map(|(package, extras)| {
            extras
                .into_iter()
                .map(move |extra| (package.clone(), extra))
        })
        .collect();
    let mut processed_extras = BTreeSet::new();
    while let Some((parent, extra)) = pending_extras.pop_first() {
        if !processed_extras.insert((parent.clone(), extra.clone())) {
            continue;
        }
        let Some(package) = packages_by_name.get(&parent) else {
            continue;
        };
        let Some(optional_dependencies) = package
            .get("optional-dependencies")
            .and_then(toml::Value::as_table)
        else {
            continue;
        };
        let Some(dependencies) = optional_dependencies
            .iter()
            .find(|(name, _)| canonical_conda_name(name) == extra)
            .map(|(_, dependencies)| dependencies)
            .and_then(toml::Value::as_array)
        else {
            continue;
        };
        for dependency in dependencies {
            let Some((child, child_extras)) = active_uv_dependency(dependency, &parent, target)?
            else {
                continue;
            };
            graph.edges.insert(UvDependencyEdge {
                parent: parent.clone(),
                child: child.clone(),
            });
            pending_extras.extend(
                child_extras
                    .into_iter()
                    .map(|child_extra| (child.clone(), child_extra)),
            );
        }
    }

    Ok(graph)
}

fn package_resolution_active(
    package: &toml::Value,
    name: &str,
    version: &str,
    target: &MarkerEnvironment,
) -> Result<bool> {
    let Some(markers) = package.get("resolution-markers") else {
        return Ok(true);
    };
    let markers = markers.as_array().ok_or_else(|| {
        anyhow!(
            "uv.lock: package `{name}=={version}` has non-array \
             `resolution-markers`"
        )
    })?;
    for marker in markers {
        let marker = marker.as_str().ok_or_else(|| {
            anyhow!(
                "uv.lock: package `{name}=={version}` has non-string \
                 `resolution-markers` entry"
            )
        })?;
        let marker = MarkerTree::from_str(marker).with_context(|| {
            format!("parsing uv.lock resolution marker `{marker}` for `{name}=={version}`")
        })?;
        if marker.evaluate(target, &[]) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn active_uv_dependency(
    dependency: &toml::Value,
    parent: &str,
    target: &MarkerEnvironment,
) -> Result<Option<(String, BTreeSet<String>)>> {
    match dependency {
        toml::Value::Table(table) => {
            if let Some(marker) = table.get("marker") {
                let marker = marker.as_str().ok_or_else(|| {
                    anyhow!("uv.lock: dependency of package `{parent}` has non-string `marker`")
                })?;
                let marker = MarkerTree::from_str(marker).with_context(|| {
                    format!("parsing uv.lock dependency marker `{marker}` of package `{parent}`")
                })?;
                if !marker.evaluate(target, &[]) {
                    return Ok(None);
                }
            }
            let raw_child = table
                .get("name")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| {
                    anyhow!("uv.lock: dependency of package `{parent}` missing `name`")
                })?;
            let extras = match table.get("extra") {
                Some(extras) => extras
                    .as_array()
                    .ok_or_else(|| {
                        anyhow!(
                            "uv.lock: dependency `{raw_child}` of package `{parent}` has \
                             non-array `extra`"
                        )
                    })?
                    .iter()
                    .map(|extra| {
                        extra.as_str().map(canonical_conda_name).ok_or_else(|| {
                            anyhow!(
                                "uv.lock: dependency `{raw_child}` of package `{parent}` has \
                                 non-string extra"
                            )
                        })
                    })
                    .collect::<Result<_>>()?,
                None => BTreeSet::new(),
            };
            Ok(Some((canonical_conda_name(raw_child), extras)))
        }
        toml::Value::String(raw_requirement) => {
            let requirement: Requirement =
                crate::pep508_lenient::parse_requirement_lenient(raw_requirement).with_context(|| {
                    format!("parsing uv.lock dependency `{raw_requirement}` of package `{parent}`")
                })?;
            if !requirement.marker.evaluate(target, &[]) {
                return Ok(None);
            }
            let extras = requirement
                .extras
                .iter()
                .map(|extra| canonical_conda_name(extra.as_ref()))
                .collect();
            Ok(Some((
                canonical_conda_name(requirement.name.as_ref()),
                extras,
            )))
        }
        _ => bail!(
            "uv.lock: dependency of package `{parent}` is neither a table nor a \
             requirement string"
        ),
    }
}

fn workspace_owned_drops_from_lock(
    req: &UvClosureRequest,
    uv_lock: &str,
) -> Result<BTreeSet<String>> {
    let mut dropped = req.workspace_owned.dropped_without_uv();
    if req.workspace_owned.conda_providers().next().is_none() {
        return Ok(dropped);
    }
    let document: toml::Value =
        toml::from_str(uv_lock).context("parsing uv.lock for workspace-owned providers")?;
    let selected: BTreeSet<(String, uv_pep508::uv_pep440::Version)> = document
        .get("package")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|package| {
            let version =
                uv_pep508::uv_pep440::Version::from_str(package.get("version")?.as_str()?).ok()?;
            Some((
                canonical_conda_name(package.get("name")?.as_str()?),
                version,
            ))
        })
        .collect();
    for (name, _conda_name, version, _provenance) in req.workspace_owned.conda_providers() {
        let version = uv_pep508::uv_pep440::Version::from_str(version).with_context(|| {
            format!(
                "parsing workspace-owned provider version `{version}` for `{}`",
                name.as_str()
            )
        })?;
        if selected.contains(&(name.as_str().to_string(), version)) {
            dropped.insert(name.as_str().to_string());
        }
    }
    Ok(dropped)
}

fn closure_metadata_from_lock(
    req: &UvClosureRequest,
    uv_lock: &str,
) -> Result<(UvDependencyGraph, BTreeSet<String>)> {
    // Workspace-owned validation remains authoritative and fail-loud. The
    // retained graph is diagnostic context only: if a future uv lock shape is
    // ambiguous or unparseable, keep the successful closure and let conflict
    // diagnostics fall back to their leaf-level suggestion.
    let owned_drops = workspace_owned_drops_from_lock(req, uv_lock)?;
    let dependency_graph =
        match crate::relax::marker_env_for(&req.conda_subdir, &req.python_version)
            .and_then(|target| parse_uv_dependency_graph(uv_lock, &target))
        {
            Ok(graph) => graph,
            Err(error) => {
                tracing::warn!(
                    bundle = %req.bundle,
                    error = %format!("{error:#}"),
                    "uv closure: dependency graph unavailable; conflict diagnostics \
                     will fall back to leaf-level suggestions",
                );
                UvDependencyGraph::default()
            }
        };
    Ok((dependency_graph, owned_drops))
}

/// Process-wide memo for [`validate_built_wheel_sources`], keyed by
/// [`built_source_validation_key`]. The expensive half of validation is
/// `read_metadata_strict`, which inflates every ZIP member: an isaacsim
/// extscache wheel is ~5.9 GB and costs ~45 s per read. A closure is
/// re-validated once per relax retry (measured: isaac-pack-latest validated
/// 5x in one solve, 302.7 s total, all of it identical work), so the first
/// computation pays for the whole run.
#[allow(clippy::type_complexity)]
static BUILT_SOURCE_VALIDATION_MEMO: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, (BTreeMap<String, PathBuf>, String)>>,
> = std::sync::OnceLock::new();

#[allow(clippy::type_complexity)]
fn built_source_validation_memo()
-> &'static std::sync::Mutex<std::collections::HashMap<String, (BTreeMap<String, PathBuf>, String)>>
{
    BUILT_SOURCE_VALIDATION_MEMO.get_or_init(Default::default)
}

/// Cheap identity for one `validate_built_wheel_sources` call: the requested
/// sources, each source file's `(len, mtime)`, the resolution target, and the
/// explicit pins actually consulted. `None` whenever an input cannot be
/// stat'd, which forces the full validation path rather than trusting a
/// possibly-stale entry — a memo hit must never be able to accept a wheel the
/// full path would have rejected.
fn built_source_validation_key(
    req: &UvClosureRequest,
    target: &ResolutionTarget,
) -> Option<String> {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(b"retread-built-wheel-source-memo-v1\0");
    let field = |hasher: &mut Sha256, value: &[u8]| {
        hasher.update((value.len() as u64).to_be_bytes());
        hasher.update(value);
    };
    field(&mut hasher, target.python_version().as_bytes());
    field(&mut hasher, target.conda_subdir().as_bytes());
    for (requested_name, path) in &req.built_wheel_sources {
        let metadata = std::fs::metadata(path).ok()?;
        let mtime = metadata
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        field(&mut hasher, requested_name.as_bytes());
        field(&mut hasher, path.as_os_str().as_encoded_bytes());
        hasher.update(metadata.len().to_be_bytes());
        hasher.update(mtime.as_secs().to_be_bytes());
        hasher.update(mtime.subsec_nanos().to_be_bytes());
        // Only the pin for this name is consulted by validation.
        let pin = req
            .explicit_pins
            .get(&canonical_conda_name(requested_name))
            .map(String::as_str)
            .unwrap_or("");
        field(&mut hasher, pin.as_bytes());
    }
    Some(format!("{:x}", hasher.finalize()))
}

/// C12: how many built-wheel sources are validated at once. Each unit is one
/// read-only strict read of one multi-gigabyte wheel, so the bound is the
/// point where more readers stop buying throughput on one filesystem, not a
/// CPU count. Kept a constant deliberately: it must not be settable per run,
/// because a validation that behaves differently between two runs cannot be
/// used to prove two locks identical.
const BUILT_SOURCE_VALIDATION_PARALLELISM: usize = 4;

/// One built-wheel source that passed every validation check, carrying exactly
/// the three values the caller folds into the closure fingerprint plus the
/// canonicalized path it writes back into the request.
struct ValidatedBuiltSource {
    canonical_name: String,
    path: PathBuf,
    path_text: String,
    sha256: String,
}

/// Validate ONE built-wheel source. Extracted from `validate_built_wheel_sources`
/// so the sources can be validated on a bounded pool; the body is the serial
/// loop's body, unchanged, and it reads only the one file it is given.
fn validate_one_built_wheel_source(
    requested_name: &str,
    path: &Path,
    explicit_pin: Option<&str>,
    target: &ResolutionTarget,
) -> Result<ValidatedBuiltSource> {
    if !path.is_absolute() {
        bail!(
            "built-wheel source `{requested_name}` must be an absolute path, got {}",
            path.display(),
        );
    }
    let path = std::fs::canonicalize(path).with_context(|| {
        format!(
            "canonicalizing built-wheel source `{requested_name}` at {}",
            path.display(),
        )
    })?;
    if !path.is_file() {
        bail!(
            "built-wheel source `{requested_name}` is missing or not a regular file: {}",
            path.display()
        );
    }
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("built-wheel source path has no UTF-8 filename"))?;
    if crate::pypi::score_wheel(filename, target.wheel_target()) < 0 {
        bail!(
            "built-wheel source `{requested_name}` has incompatible artifact `{filename}` for python {} on {}",
            target.python_version(),
            target.conda_subdir(),
        );
    }
    let (filename_name, filename_version) = crate::pypi::wheel_filename_identity(filename)
        .ok_or_else(|| anyhow!("built-wheel source has invalid PEP 427 filename `{filename}`"))?;
    let requested_name_canonical = canonical_conda_name(requested_name);
    if canonical_conda_name(&filename_name) != requested_name_canonical {
        bail!(
            "built-wheel source identity mismatch: request names `{requested_name_canonical}` but filename names `{filename_name}`"
        );
    }
    // bench (measurement only): the strict read decompresses every ZIP
    // member, so its cost tracks the wheel's on-disk size. C10 serves it
    // from an attested content record when the bytes are already
    // identified, which turns that cost into one central-directory walk;
    // record both so the two doors stay comparable in the same units.
    //
    // p6w merge note: c10's swap landed on the SERIAL loop this branch had
    // already refactored into this helper, so git could not place it. Both
    // sides are kept -- the parallel validation above, and c10's content
    // record door here -- rather than either being dropped to resolve.
    // p6z merge note: p6x's side of this hunk was the same lines WITHOUT the
    // note; the note is comment-only and is kept.
    let source_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let read_metadata_started = std::time::Instant::now();
    let metadata = crate::wheel_content::read_metadata_verified(&path, None)
        .with_context(|| format!("validating built-wheel source {}", path.display()))?;
    tracing::info!(
        source = %requested_name_canonical,
        path = %path.display(),
        bytes = source_bytes,
        elapsed_ms = read_metadata_started.elapsed().as_millis() as u64,
        "bench: built-wheel source metadata read",
    );
    if canonical_conda_name(&metadata.name) != requested_name_canonical {
        bail!(
            "built-wheel source identity mismatch: request names `{requested_name_canonical}` but METADATA names `{}`",
            metadata.name,
        );
    }
    let metadata_version = uv_pep508::uv_pep440::Version::from_str(&metadata.version)
        .with_context(|| {
            format!(
                "invalid built-wheel METADATA version `{}`",
                metadata.version
            )
        })?;
    if metadata_version != filename_version {
        bail!(
            "built-wheel source version mismatch: filename has `{filename_version}` but METADATA has `{metadata_version}`"
        );
    }
    if let Some(expected_version) = explicit_pin {
        let expected_version = uv_pep508::uv_pep440::Version::from_str(expected_version)
            .with_context(|| format!("invalid built-wheel pin `{expected_version}`"))?;
        if expected_version != metadata_version {
            bail!(
                "built-wheel source `{requested_name_canonical}` is `{metadata_version}` but the explicit pin requires `{expected_version}`"
            );
        }
    }
    let path_text = path.to_string_lossy().into_owned();
    Ok(ValidatedBuiltSource {
        canonical_name: requested_name_canonical,
        path,
        path_text,
        sha256: metadata.sha256,
    })
}

fn validate_built_wheel_sources(
    req: &mut UvClosureRequest,
    target: &ResolutionTarget,
) -> Result<String> {
    use sha2::{Digest, Sha256};

    // Memo lookup BEFORE the `mem::take` below, so a hit leaves `req` holding
    // the same normalized (canonicalized) sources the full path would have
    // written back. Errors are never memoized: an invalid source re-fails.
    let memo_key = built_source_validation_key(req, target);
    if let Some(key) = memo_key.as_ref() {
        let hit = built_source_validation_memo()
            .lock()
            .ok()
            .and_then(|memo| memo.get(key).cloned());
        if let Some((normalized_sources, fingerprint)) = hit {
            tracing::info!(
                sources = normalized_sources.len(),
                "bench: built-wheel source validation memo hit",
            );
            req.built_wheel_sources = normalized_sources;
            return Ok(fingerprint);
        }
    }

    let sources = std::mem::take(&mut req.built_wheel_sources);
    // C12: every check below is read-only and touches exactly one source
    // file, and `read_metadata_strict` -- which inflates every ZIP member --
    // dominates all of them. The sources are therefore validated on a bounded
    // pool instead of one after another. Nothing about the RESULT changes:
    // the requested order is preserved end to end, the fingerprint is folded
    // in that order after the pool joins, and the error returned is the one
    // belonging to the FIRST failing source in that order -- which is exactly
    // what the serial loop returned. No worker writes anything.
    let ordered: Vec<(String, PathBuf)> = sources.into_iter().collect();
    let pins: Vec<Option<String>> = ordered
        .iter()
        .map(|(requested_name, _)| {
            req.explicit_pins
                .get(&canonical_conda_name(requested_name))
                .cloned()
        })
        .collect();
    let workers = BUILT_SOURCE_VALIDATION_PARALLELISM.min(ordered.len());
    let mut validated: Vec<(usize, Result<ValidatedBuiltSource>)> = if workers <= 1 {
        ordered
            .iter()
            .enumerate()
            .map(|(index, (requested_name, path))| {
                (
                    index,
                    validate_one_built_wheel_source(
                        requested_name,
                        path,
                        pins[index].as_deref(),
                        target,
                    ),
                )
            })
            .collect()
    } else {
        let ordered_ref = &ordered;
        let pins_ref = &pins;
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|worker| {
                    scope.spawn(move || {
                        // Static stride assignment: worker `w` owns indices
                        // w, w+workers, ... Each index is owned by exactly one
                        // worker, so no two workers ever touch one source.
                        let mut local = Vec::new();
                        let mut index = worker;
                        while index < ordered_ref.len() {
                            let (requested_name, path) = &ordered_ref[index];
                            local.push((
                                index,
                                validate_one_built_wheel_source(
                                    requested_name,
                                    path,
                                    pins_ref[index].as_deref(),
                                    target,
                                ),
                            ));
                            index += workers;
                        }
                        local
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| {
                    handle
                        .join()
                        .expect("built-wheel source validation worker panicked")
                })
                .collect()
        })
    };
    validated.sort_by_key(|(index, _)| *index);
    let mut normalized_sources = BTreeMap::new();
    let mut fingerprint = Sha256::new();
    fingerprint.update(b"retread-built-wheel-sources-v1\0");
    for (index, outcome) in validated {
        let source = outcome?;
        for value in [
            source.canonical_name.as_bytes(),
            source.path_text.as_bytes(),
            source.sha256.as_bytes(),
        ] {
            fingerprint.update((value.len() as u64).to_be_bytes());
            fingerprint.update(value);
        }
        normalized_sources.insert(ordered[index].0.clone(), source.path);
    }
    req.built_wheel_sources = normalized_sources;
    let fingerprint = format!("{:x}", fingerprint.finalize());
    if let Some(key) = memo_key {
        if let Ok(mut memo) = built_source_validation_memo().lock() {
            memo.insert(key, (req.built_wheel_sources.clone(), fingerprint.clone()));
        }
    }
    Ok(fingerprint)
}

/// Compute the closure for `req` under `project_dir` (created if absent):
/// write the synthesized project, run `uv lock` + `uv export`, parse the
/// pylock. `recorded_uv_version` (when Some, e.g. from a committed lock)
/// triggers the skew warning; the version used is also persisted next to
/// the project so back-to-back runs self-check.
pub async fn compute_closure(
    req: &UvClosureRequest,
    project_dir: &Path,
    uv_cache_dir: &Path,
    recorded_uv_version: Option<&str>,
    sdist_build_policy: crate::config::SdistBuildPolicy,
) -> Result<UvClosure> {
    let python = normalized_python_minor(&req.python_version)?;
    let target = ResolutionTarget::try_for_subdir(&python.version(), &req.conda_subdir)?;
    compute_closure_for_target(
        req,
        &target,
        project_dir,
        uv_cache_dir,
        recorded_uv_version,
        sdist_build_policy,
    )
    .await
}

pub(crate) async fn compute_closure_for_target(
    req: &UvClosureRequest,
    target: &ResolutionTarget,
    project_dir: &Path,
    uv_cache_dir: &Path,
    recorded_uv_version: Option<&str>,
    sdist_build_policy: crate::config::SdistBuildPolicy,
) -> Result<UvClosure> {
    // Validate and normalize before inspecting any cache state or spawning uv.
    // The caller-supplied immutable target is the single contract threaded
    // through project namespaces, subprocess arguments, and pylock selection.
    let python = normalized_python_minor(&req.python_version)?;
    if target.python_version() != python.version() || target.conda_subdir() != req.conda_subdir {
        bail!(
            "uv request target mismatch: request is {} on {} but resolved target is {} on {}",
            python.version(),
            req.conda_subdir,
            target.python_version(),
            target.conda_subdir(),
        );
    }
    let normalized_req = req.clone();
    let target_for_validation = target.clone();
    let validate_started = std::time::Instant::now();
    let built_source_count = normalized_req.built_wheel_sources.len();
    let (normalized_req, built_source_fingerprint) = tokio::task::spawn_blocking(move || {
        let mut normalized_req = normalized_req;
        let fingerprint =
            validate_built_wheel_sources(&mut normalized_req, &target_for_validation)?;
        Ok::<_, anyhow::Error>((normalized_req, fingerprint))
    })
    .await
    .context("built-wheel source validation task panicked")??;
    tracing::info!(
        bundle = %normalized_req.bundle,
        sources = built_source_count,
        elapsed_ms = validate_started.elapsed().as_millis() as u64,
        "bench: validate_built_wheel_sources",
    );
    let req = &normalized_req;
    let project_dir_storage = resolution_project_dir(project_dir, target);
    let uv_cache_dir_storage = announced_artifact_uv_cache_dir(uv_cache_dir, target, &req.bundle);
    let project_dir = project_dir_storage.as_path();
    let uv_cache_dir = uv_cache_dir_storage.as_path();
    let resolution_identity = target.resolution_identity();
    let project_lock_started = std::time::Instant::now();
    let _project_lock = acquire_closure_project_lock(project_dir).await?;
    tracing::info!(
        bundle = %req.bundle,
        project = %project_dir.display(),
        elapsed_ms = project_lock_started.elapsed().as_millis() as u64,
        "bench: acquire_closure_project_lock",
    );
    let detect_uv_started = std::time::Instant::now();
    let (uv_bin, uv_version) = detect_uv().await?;
    tracing::info!(
        bundle = %req.bundle,
        elapsed_ms = detect_uv_started.elapsed().as_millis() as u64,
        "bench: detect_uv",
    );
    tracing::info!(
        uv = %uv_bin.display(),
        version = %uv_version,
        bundle = %req.bundle,
        python = %python.identity(),
        subdir = %req.conda_subdir,
        "uv closure: resolving via uv",
    );
    warn_on_uv_version_skew(&uv_version, recorded_uv_version);
    let meta_path = project_dir.join(META_FILE);
    if recorded_uv_version.is_none()
        && let Ok(prev) = std::fs::read_to_string(&meta_path)
        && let Ok(meta) = serde_json::from_str::<ClosureMeta>(&prev)
        && meta.schema == CLOSURE_CACHE_SCHEMA
        && meta.resolution_target == resolution_identity
    {
        warn_on_uv_version_skew(&uv_version, Some(&meta.uv_version));
    }

    tokio::fs::create_dir_all(project_dir)
        .await
        .with_context(|| format!("creating uv project dir {}", project_dir.display()))?;
    tokio::fs::create_dir_all(uv_cache_dir)
        .await
        .with_context(|| format!("creating uv cache dir {}", uv_cache_dir.display()))?;
    let workspace_provider_dir = materialize_workspace_owned_providers(req, project_dir)?;
    let resolved_constraints = effective_constraints(req);
    let no_emit_packages = effective_no_emit(req);
    // Sync, like `materialize_workspace_owned_providers` just above: both write
    // the same project directory and neither may race the other.
    let (pyproject_text, _stubs) = write_closure_pyproject(req, project_dir)?;
    tokio::fs::write(
        project_dir.join(PROVENANCE_FILE),
        provenance_json(&resolved_constraints)?,
    )
    .await
    .context("writing constraints.provenance.json")?;

    let run = |args: Vec<String>| {
        let uv_bin = uv_bin.clone();
        let project_dir = project_dir.to_path_buf();
        let uv_cache_dir = uv_cache_dir.to_path_buf();
        let bundle = req.bundle.clone();
        async move {
            run_uv_closure_command(
                &uv_bin,
                &args,
                &project_dir,
                &uv_cache_dir,
                UvChildTracing::Traced,
                &bundle,
            )
            .await
        }
    };

    // -- uv lock (Pass A) --------------------------------------------------
    // Pass A uses retread's normal restrictions. On failure, `compute_
    // closure` runs a STRUCTURED two-pass detection (Pass B, relaxed) to
    // name the offenders exactly -- see the `HealNeeded` module doc.
    let lock_args = build_lock_args(
        project_dir,
        &python.identity(),
        &req.index_urls,
        workspace_provider_dir.as_deref(),
        req.offline,
        LockRelaxations::PASS_A,
    );

    // Stale-lock guard: `uv lock` reuses a pre-existing uv.lock whenever
    // it still satisfies the pyproject TEXT -- it cannot see the CLI
    // flags above, so a lock written by a different backend version /
    // flag set survives validation while pinning packages to the wrong
    // index. Drop the lock (forcing a fresh resolve) whenever the
    // recorded input fingerprint is absent or different.
    //
    // ISSUE #10 PERF ROOT CAUSE (why cross-run reuse used to always miss):
    // the fingerprint is over the SYNTHESIZED pyproject. A HEALED run writes
    // the meta for the pinned pyproject (explicit_pins + built-wheel
    // path-sources appended). The next run's FIRST Pass A started PINLESS,
    // so its pyproject -- and therefore its fingerprint -- never matched the
    // recorded one; the healed uv.lock was discarded and the whole 9-min
    // closure re-resolved from scratch every time. The persisted heal facts
    // (see `HealFacts` / `load_heal_facts`, re-seeded into the ledgers before
    // the first solve) make Pass A carry the same pins the meta was written
    // for, so the fingerprint matches and this guard KEEPS the lock -> uv
    // fast-relocks instead of re-resolving.
    let export_args = build_export_args(project_dir, &no_emit_packages, req.offline);
    let fingerprint = closure_inputs_fingerprint_with_built_sources(
        &pyproject_text,
        &lock_args,
        &export_args,
        &uv_version,
        &resolution_identity,
        &built_source_fingerprint,
    );
    let lock_file = project_dir.join("uv.lock");
    let pylock_file = project_dir.join(PYLOCK_FILE);
    let trio_present = [
        lock_file.as_path(),
        pylock_file.as_path(),
        meta_path.as_path(),
    ]
    .into_iter()
    .map(Path::try_exists)
    .collect::<std::io::Result<Vec<_>>>()?;
    let trio_count = trio_present.iter().filter(|present| **present).count();
    if (1..3).contains(&trio_count) {
        tracing::warn!(
            bundle = %req.bundle,
            "uv closure: cached lock/pylock/meta transaction is incomplete; purging all three",
        );
        invalidate_cached_closure(project_dir)?;
    }
    let recorded_fingerprint = std::fs::read_to_string(&meta_path)
        .ok()
        .and_then(|s| serde_json::from_str::<ClosureMeta>(&s).ok())
        .filter(|meta| {
            meta.schema == CLOSURE_CACHE_SCHEMA && meta.resolution_target == resolution_identity
        })
        .map(|m| m.inputs_fingerprint);
    let fingerprint_matches = recorded_fingerprint.as_deref() == Some(fingerprint.as_str());

    // FULL-SKIP reuse (issue #10 perf, the warm path): identical resolution
    // inputs => identical exported pylock, so re-parse the one on disk and
    // return WITHOUT invoking uv at all. Measured motivation: even with a
    // valid uv.lock kept by the guard below, a bare `uv lock` re-validated
    // every package's metadata against pypi.nvidia.com (no PEP 658 sidecars
    // -> per-package range reads, ~9.5 min for the isaac closure) -- as
    // expensive as a cold resolve. The fingerprint covers the pyproject,
    // the lock flag vector, the export flag vector (`--no-emit-package`
    // set), and the uv version, so any drift takes the normal path. A parse
    // failure (corrupt/truncated pylock) also falls through.
    if fingerprint_matches && lock_file.exists() && pylock_file.exists() {
        match tokio::fs::read_to_string(&pylock_file).await {
            Ok(pylock) => {
                let exclude: BTreeSet<String> = no_emit_packages
                    .iter()
                    .map(|n| canonical_conda_name(n))
                    .collect();
                match parse_pylock_closure(&pylock, target.wheel_target(), &exclude, &uv_version) {
                    Ok(mut closure) => match tokio::fs::read_to_string(&lock_file).await {
                        Ok(uv_lock) => match closure_metadata_from_lock(req, &uv_lock) {
                            Ok((dependency_graph, owned_drops)) => {
                                closure.dependency_graph = dependency_graph;
                                closure.auto_dropped.extend(owned_drops);
                                attach_effective_input_requirements(&mut closure, req)?;
                                hash_unhashed_index_wheels(&mut closure).await?;
                                tracing::info!(
                                    bundle = %req.bundle,
                                    wheels = closure.wheels.len(),
                                    pins = closure.pins.len(),
                                    "uv closure: inputs unchanged; reusing exported pylock \
                                     (no uv invocation)",
                                );
                                return Ok(closure);
                            }
                            Err(error) => {
                                tracing::warn!(
                                    bundle = %req.bundle,
                                    error = %format!("{error:#}"),
                                    "uv closure: cached uv.lock unusable for closure metadata; \
                                     re-resolving",
                                );
                                invalidate_cached_closure(project_dir)?;
                            }
                        },
                        Err(error) => {
                            tracing::warn!(
                                bundle = %req.bundle,
                                error = %error,
                                "uv closure: cached uv.lock unreadable; re-resolving",
                            );
                            invalidate_cached_closure(project_dir)?;
                        }
                    },
                    Err(e) => {
                        tracing::warn!(
                            bundle = %req.bundle,
                            error = %format!("{e:#}"),
                            "uv closure: cached pylock unusable; re-resolving",
                        );
                        invalidate_cached_closure(project_dir)?;
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    bundle = %req.bundle,
                    error = %e,
                    "uv closure: cached pylock unreadable; re-resolving",
                );
                invalidate_cached_closure(project_dir)?;
            }
        }
    }

    if lock_file.exists() && !fingerprint_matches {
        tracing::info!(
            bundle = %req.bundle,
            "uv closure: resolution inputs changed since the cached uv.lock \
             was written; discarding it for a fresh resolve",
        );
        invalidate_cached_closure(project_dir)?;
    }

    // Pass A runs through the transient-index retry (p6ab / C22-4): a 503 from
    // an extra index must re-run the SAME unrelaxed command, never fall through
    // to Pass B's `--prerelease allow`.
    let lock_out = run_pass_a_with_transient_retry(&req.bundle, &lock_args, &run).await?;
    if !lock_out.status.success() {
        let stderr = String::from_utf8_lossy(&lock_out.stderr).into_owned();
        // CLASSIFY ON THE ERROR, NOT ON THE LOG. `stderr` still holds every
        // byte the child wrote (p6f) and that is what the record below keeps;
        // `stderr_error` is the same text with the child's own DEBUG/TRACE rows
        // removed. Every classifier below reads `stderr_error`.
        let stderr_error = strip_child_log_lines(&stderr);
        if stderr_error.len() != stderr.len() {
            tracing::debug!(
                bundle = %req.bundle,
                raw_bytes = stderr.len(),
                error_bytes = stderr_error.len(),
                "uv closure failure: classifying on the child's error text with its DEBUG/TRACE rows removed"
            );
        }
        let attributions = attribute_conflict(&stderr_error, &resolved_constraints.provenance);
        // Machine-readable record next to the project (spec §4a).
        let record = serde_json::json!({
            "bundle": req.bundle,
            "python": req.python_version,
            "platform": req.conda_subdir,
            "uv_stderr": stderr,
            "attributions": attributions,
        });
        let _ = std::fs::write(
            project_dir.join(CONFLICT_FILE),
            serde_json::to_string_pretty(&record).unwrap_or_default(),
        );
        let original_error = format_lock_failure(req, &stderr_error, &attributions);

        // The manylinux platform-tag ceiling is a DIFFERENT recovery
        // layer's job (glibc relaxation, `installer::is_platform_tag_
        // conflict`) -- never enter the sdist/prerelease two-pass for it
        // (Pass B could "heal" it by building an sdist for a package that
        // publishes wheels for other platforms, stealing the glibc-relax
        // path's ownership).
        if crate::installer::is_platform_tag_conflict(&stderr_error) {
            // Law 9: this arm REFUSES a closure and hands it to a different
            // recovery layer. It used to do so silently, which is how it went
            // unnoticed that p6f's child tracing had made it fire on every
            // failure. Name the criterion and the layer that owns it.
            tracing::warn!(
                bundle = %req.bundle,
                python = %req.python_version,
                platform = %req.conda_subdir,
                "uv closure: classified as a manylinux PLATFORM-TAG rejection, so the \
                 workspace-fact override and learned-fact yield are DELIBERATELY skipped \
                 -- glibc relaxation owns this failure (installer::is_platform_tag_conflict). \
                 If that is wrong, this closure never gets its fact yields."
            );
            bail!("{original_error}");
        }

        if let Some(needed) = workspace_fact_override_needed(req, &attributions, &original_error) {
            return Err(anyhow::Error::new(needed));
        }
        // A LEARNED workspace conda fact that a hard requirement in the
        // closure excludes yields (F13 turn 2) -- drop it and re-lock rather
        // than letting a float from a sibling env's last solve veto a wheel's
        // own `Requires-Dist`.
        if let Some(needed) = learned_fact_yield_needed(&attributions, &original_error) {
            return Err(anyhow::Error::new(needed));
        }

        // -- uv lock (Pass B): relax the offending restrictions ----------
        // Same invocation as Pass A, single-sourced through
        // `build_lock_args`, differing ONLY by the known relaxations
        // (drop `--no-build` under `sdist-build = "auto"`, and set
        // `--prerelease allow` always). Pass B may build sdists to extract
        // metadata; those artifacts are discarded (we only inspect the
        // resolved lock). Pass B inherits Pass A's `--offline` flag: an
        // offline replay stays offline (deterministic/sandbox-safe) and
        // simply fails Pass B if it can't fetch sdist metadata, which then
        // surfaces Pass A's error below -- exactly the pre-two-pass
        // behavior.
        let pass_b_result: Result<HealNeeded> = async {
            let pass_b_args = build_lock_args(
                project_dir,
                &python.identity(),
                &req.index_urls,
                workspace_provider_dir.as_deref(),
                req.offline,
                LockRelaxations::pass_b_for(sdist_build_policy, target.is_native_build_target()),
            );
            let pass_b_out = run(pass_b_args).await?;
            if !pass_b_out.status.success() {
                // Pass B can uncover an exact-pin contradiction that Pass A's
                // no-build/prerelease error masked. Classify that conflict before
                // falling back to Pass A's error; every non-workspace or non-exact
                // conflict keeps the historical behavior.
                let pass_b_stderr = String::from_utf8_lossy(&pass_b_out.stderr).into_owned();
                let pass_b_attributions =
                    attribute_conflict(&pass_b_stderr, &resolved_constraints.provenance);
                let pass_b_error = format_lock_failure(req, &pass_b_stderr, &pass_b_attributions);
                // Law 9: Pass B's failure must reach an actor. Before this,
                // every Pass-B exit re-surfaced Pass A's text with no log and
                // no artifact, so a hard contradiction here read as Pass A's
                // (healable) error -- the F18 cert misdiagnosis.
                tracing::error!(
                    bundle = %req.bundle,
                    python = %req.python_version,
                    platform = %req.conda_subdir,
                    stderr = %pass_b_stderr.trim_end(),
                    "uv closure pass B failed: {}",
                    pass_b_stderr.trim_end(),
                );
                let pass_b_record = serde_json::json!({
                    "bundle": req.bundle,
                    "pass": "B",
                    "python": req.python_version,
                    "platform": req.conda_subdir,
                    "uv_stderr": pass_b_stderr,
                    "attributions": pass_b_attributions,
                });
                let _ = std::fs::write(
                    project_dir.join(PASS_B_CONFLICT_FILE),
                    serde_json::to_string_pretty(&pass_b_record).unwrap_or_default(),
                );
                if let Some(needed) =
                    workspace_fact_override_needed(req, &pass_b_attributions, &pass_b_error)
                {
                    return Err(anyhow::Error::new(needed));
                }
                if let Some(needed) = learned_fact_yield_needed(&pass_b_attributions, &pass_b_error)
                {
                    return Err(anyhow::Error::new(needed));
                }
                bail!("{}", both_passes_failed(&original_error, &pass_b_error));
            }

            // Pass B resolved. Export its lock and read the offenders
            // STRUCTURALLY from the pylock document (no stderr prose parsing).
            let pass_b_export = run(build_export_args(
                project_dir,
                &no_emit_packages,
                req.offline,
            ))
            .await?;
            if !pass_b_export.status.success() {
                // Can't inspect the Pass B lock -> fall back to Pass A's error.
                bail!("{original_error}");
            }
            let pass_b_pylock = tokio::fs::read_to_string(project_dir.join(PYLOCK_FILE))
                .await
                .context("reading Pass-B pylock for offender detection")?;
            let offenders = classify_pylock_offenders(&pass_b_pylock)?;
            if offenders.sdist_only.is_empty() && offenders.prerelease.is_empty() {
                // Pass B succeeded but named no healable offender (whatever the
                // relaxation flipped, it isn't a class we repair) -> surface
                // Pass A's error rather than loop.
                bail!("{original_error}");
            }
            Ok(HealNeeded {
                sdist_only: offenders.sdist_only,
                prerelease: offenders.prerelease,
                original_error,
            })
        }
        .await;
        // Pass B is diagnostic only. Never leave its relaxed uv.lock/pylock
        // paired with a Pass-A metadata record, regardless of how Pass B exits.
        invalidate_cached_closure(project_dir)?;
        return match pass_b_result {
            Ok(needed) => Err(anyhow::Error::new(needed)),
            Err(error) => Err(error),
        };
    }

    // -- uv export ---------------------------------------------------------
    // Same vector the fingerprint above was computed over.
    let export_out = run(export_args).await?;
    if !export_out.status.success() {
        bail!(
            "uv export failed for bundle `{}`:\n{}",
            req.bundle,
            String::from_utf8_lossy(&export_out.stderr),
        );
    }

    let pylock = tokio::fs::read_to_string(project_dir.join(PYLOCK_FILE))
        .await
        .context("reading exported pylock.retread.toml")?;
    // Belt-and-braces authoritative post-filter (AMENDMENT A1).
    let exclude: BTreeSet<String> = no_emit_packages
        .iter()
        .map(|n| canonical_conda_name(n))
        .collect();
    let mut closure = parse_pylock_closure(&pylock, target.wheel_target(), &exclude, &uv_version)?;
    let uv_lock = tokio::fs::read_to_string(&lock_file)
        .await
        .context("reading uv.lock closure metadata")?;
    let (dependency_graph, owned_drops) = closure_metadata_from_lock(req, &uv_lock)?;
    closure.dependency_graph = dependency_graph;
    closure.auto_dropped.extend(owned_drops);
    attach_effective_input_requirements(&mut closure, req)?;
    hash_unhashed_index_wheels(&mut closure).await?;

    write_closure_meta_atomic(
        &meta_path,
        &ClosureMeta {
            schema: CLOSURE_CACHE_SCHEMA.to_string(),
            resolution_target: resolution_identity,
            uv_version: uv_version.clone(),
            inputs_fingerprint: fingerprint,
        },
    )?;

    tracing::info!(
        bundle = %req.bundle,
        wheels = closure.wheels.len(),
        pins = closure.pins.len(),
        "uv closure: resolved",
    );
    Ok(closure)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn uv_env_value(command: &std::process::Command, key: &str) -> Option<OsString> {
        command
            .get_envs()
            .find(|(name, _)| *name == OsStr::new(key))
            .map(|(_, value)| {
                value
                    .expect("uv lock budget was removed, not set")
                    .to_os_string()
            })
    }

    #[test]
    fn uv_lock_budget_defaults_when_the_caller_declared_none() {
        let mut command = std::process::Command::new("uv");
        apply_uv_lock_budget_with(&mut command, None);
        assert_eq!(
            uv_env_value(&command, UV_LOCK_TIMEOUT_ENV).as_deref(),
            Some(OsStr::new(DEFAULT_UV_LOCK_TIMEOUT_SECS)),
            "a uv child spawned without a declared budget must not inherit uv's 300 s default",
        );
    }

    #[test]
    fn uv_lock_budget_respects_a_caller_declared_value() {
        let mut command = std::process::Command::new("uv");
        apply_uv_lock_budget_with(&mut command, Some(OsString::from("120")));
        assert_eq!(
            uv_env_value(&command, UV_LOCK_TIMEOUT_ENV).as_deref(),
            Some(OsStr::new("120")),
            "an explicit UV_LOCK_TIMEOUT from the caller is authoritative",
        );
    }

    #[test]
    fn uv_lock_budget_ignores_an_empty_caller_value() {
        let mut command = std::process::Command::new("uv");
        apply_uv_lock_budget_with(&mut command, Some(OsString::new()));
        assert_eq!(
            uv_env_value(&command, UV_LOCK_TIMEOUT_ENV).as_deref(),
            Some(OsStr::new(DEFAULT_UV_LOCK_TIMEOUT_SECS)),
        );
    }

    #[test]
    fn the_reproducible_hash_seed_overrides_an_inherited_random_one() {
        let mut command = std::process::Command::new("uv");
        // The ambient state this actually runs in: a shell that set the seed
        // to `random`, or (the usual case) left it unset entirely.
        command.env(PYTHON_HASH_SEED_ENV, "random");
        apply_reproducible_python_hash_seed(&mut command);
        assert_eq!(
            uv_env_value(&command, PYTHON_HASH_SEED_ENV).as_deref(),
            Some(OsStr::new("0")),
            "an inherited seed is the defect, not a caller preference; it must be overridden",
        );
        assert_eq!(
            REPRODUCIBLE_PYTHON_HASH_SEED, "0",
            "the seed a later reader reproduces without consulting a log",
        );
    }

    // ---- DET-1-5: the AMBIENT seed, which the backend can only refuse ------
    // The three arms of DET-1-4-1 (job 6001140), as three cases. `apply_*`
    // above pins the seed on children this backend execs; these cover the seed
    // it INHERITS, which is the one that reached pixi's in-process PEP 517
    // child and moved 28 lines of the `gym` block.

    #[test]
    fn the_ambient_seed_check_accepts_the_reproducible_value() {
        // Arms D1 and D2: `PYTHONHASHSEED=0` exported into the launching
        // shell. Their gym blocks came back byte-identical.
        check_ambient_python_hash_seed_value(Some(OsString::from(
            REPRODUCIBLE_PYTHON_HASH_SEED,
        )))
        .expect("the pinned seed is exactly what the wrapper exports");
    }

    #[test]
    fn the_ambient_seed_check_refuses_an_absent_seed() {
        // Arm E: absent from /proc/<pixi.real pid>/environ. This is the shape
        // that actually occurs -- unset, and unset means random per process.
        let error = check_ambient_python_hash_seed_value(None)
            .expect_err("an absent seed must refuse, not default");
        assert!(
            matches!(error, PreflightError::PythonHashSeed { got: None }),
            "an absent seed is reported as absent, not as an empty value",
        );
        assert_eq!(error.exit_code(), 12, "a distinguishable exit code");
        let message = error.to_string();
        assert!(
            message.contains("<absent from the environment>"),
            "the message says the seed was absent: {message}",
        );
        assert!(
            message.contains("export PYTHONHASHSEED=0"),
            "the message names the ACTUATOR, not just the fault: {message}",
        );
        assert!(
            message.contains(ENV_SEED_VERB),
            "the message points at the verb that keeps one authority: {message}",
        );
    }

    #[test]
    fn the_ambient_seed_check_refuses_a_wrong_seed() {
        // Not a DET-1-4-1 arm: the case a wrapper creates by exporting a value
        // of its own. A seed that is pinned but not OUR pin is still a lock
        // whose bytes no later reader can reproduce.
        let error = check_ambient_python_hash_seed_value(Some(OsString::from("random")))
            .expect_err("a seed other than the constant must refuse");
        assert!(
            matches!(
                &error,
                PreflightError::PythonHashSeed { got: Some(value) } if value == "random",
            ),
            "the refusal quotes the value it actually found",
        );
        assert!(
            error.to_string().contains("got:    `random`"),
            "the message quotes the wrong value so the operator can see it",
        );
    }


    #[test]
    fn the_env_seed_verb_prints_the_one_authority() {
        // The wrapper does `export PYTHONHASHSEED="$(<bin> env-seed)"`, so the
        // verb's output and the constant the check compares against must be
        // the same string -- that is the whole point of the verb existing.
        assert_eq!(
            crate::env_seed_verb_output(),
            format!("{REPRODUCIBLE_PYTHON_HASH_SEED}\n"),
            "the verb prints the constant and nothing else",
        );
        check_ambient_python_hash_seed_value(Some(OsString::from(
            crate::env_seed_verb_output().trim_end(),
        )))
        .expect("what the verb prints must satisfy the check it feeds");
    }

    #[test]
    fn the_closure_resolver_child_pins_the_python_hash_seed() {
        // This is the child that prepares an sdist's metadata during `uv
        // lock`. ORDER-1 (job 5980068) measured five distinct requires-dist
        // orders from five unseeded processes of gym 0.26.2's `setup.py`, and
        // nothing between that backend and `pixi.lock` re-sorts the list.
        for args in [
            vec!["lock".to_string()],
            vec![
                "export".to_string(),
                "--format".to_string(),
                "pylock.toml".to_string(),
            ],
        ] {
            let command = build_uv_closure_command(
                Path::new("uv"),
                &args,
                Path::new("/tmp"),
                Path::new("/tmp/uv-cache"),
                UvChildTracing::Traced,
            );
            assert_eq!(
                uv_env_value(command.as_std(), PYTHON_HASH_SEED_ENV).as_deref(),
                Some(OsStr::new(REPRODUCIBLE_PYTHON_HASH_SEED)),
                "the resolver child that runs PEP 517 backends must not inherit a random \
                 interpreter hash seed ({args:?})",
            );
        }
    }

    #[test]
    fn closure_uv_command_carries_a_lock_budget() {
        let command = build_uv_closure_command(
            Path::new("uv"),
            &["lock".to_string()],
            Path::new("/tmp"),
            Path::new("/tmp/uv-cache"),
            UvChildTracing::Traced,
        );
        let expected = std::env::var_os(UV_LOCK_TIMEOUT_ENV)
            .filter(|declared| !declared.is_empty())
            .unwrap_or_else(|| OsString::from(DEFAULT_UV_LOCK_TIMEOUT_SECS));
        assert_eq!(
            uv_env_value(command.as_std(), UV_LOCK_TIMEOUT_ENV),
            Some(expected),
            "the closure resolver spawns uv against a shared cache and must own the lock wait",
        );
    }


    /// A wheel whose `.dist-info/` is tiny and whose PAYLOAD is not, which
    /// is the shape of every `isaacsim*` extscache wheel: 7.85 GB of
    /// payload behind ~100 KB of metadata.
    fn write_heavy_test_wheel(
        dir: &Path,
        name: &str,
        version: &str,
        requires: &[&str],
        payload_bytes: usize,
    ) -> PathBuf {
        use std::io::Write as _;
        std::fs::create_dir_all(dir).unwrap();
        let filename = format!("{name}-{version}-py3-none-any.whl");
        let di = format!("{name}-{version}.dist-info");
        let mut metadata = format!(
            "Metadata-Version: 2.1\nName: {name}\nVersion: {version}\nRequires-Python: >=3.10\n"
        );
        for r in requires {
            metadata.push_str(&format!("Requires-Dist: {r}\n"));
        }
        let path = dir.join(&filename);
        let f = std::fs::File::create(&path).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file(format!("{name}/__init__.py"), opts).unwrap();
        // Incompressible-ish payload so `Stored` really costs the bytes.
        let mut payload = Vec::with_capacity(payload_bytes);
        let mut state: u32 = 0x12345678;
        while payload.len() < payload_bytes {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            payload.extend_from_slice(&state.to_le_bytes());
        }
        payload.truncate(payload_bytes);
        zip.write_all(&payload).unwrap();
        for (entry, body) in [
            (format!("{di}/METADATA"), metadata.clone()),
            (
                format!("{di}/WHEEL"),
                "Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n".to_string(),
            ),
            (
                format!("{di}/RECORD"),
                format!("{name}/__init__.py,,\n{di}/METADATA,,\n{di}/WHEEL,,\n{di}/RECORD,,\n"),
            ),
        ] {
            zip.start_file(&entry, opts).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        path
    }

    fn zip_member_bytes(wheel: &Path, member: &str) -> Vec<u8> {
        use std::io::Read as _;
        let mut archive = zip::ZipArchive::new(std::fs::File::open(wheel).unwrap()).unwrap();
        let mut entry = archive.by_name(member).unwrap();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        bytes
    }

    fn stub_scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "retread-p6k-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id(),
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// THE GUARD for p6k. The synthesized project must point uv at a
    /// metadata-only stand-in, never at the multi-gigabyte source: uv reads
    /// every byte of a path source before it starts solving, and that read
    /// was 524.3 s of `isaac-pack-latest`'s 526.6 s closure child in job
    /// 5697519.
    #[test]
    fn closure_project_points_uv_at_metadata_only_stubs_not_the_source_wheels() {
        let scratch = stub_scratch("points-at-stub");
        let source = write_heavy_test_wheel(
            &scratch.join("store"),
            "isaacsim_extscache_kit",
            "6.0.0.1",
            &["numpy>=1.26", "isaacsim-kernel==6.0.0.1"],
            4 * 1024 * 1024,
        );
        let project = scratch.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let mut req = sample_request();
        req.built_wheel_sources.clear();
        req.built_wheel_sources
            .insert("isaacsim-extscache-kit".to_string(), source.clone());

        // Through the PRODUCTION path -- the same call `compute_closure_for_target`
        // makes -- so reverting the wiring falsifies this guard.
        let (written, report) = write_closure_pyproject(&req, &project).unwrap();
        let report = report.expect("a request with built-wheel sources must produce stand-ins");
        assert_eq!(report.len(), 1);
        let stub = &report[0].stub;
        assert_eq!(
            written,
            std::fs::read_to_string(project.join("pyproject.toml")).unwrap(),
            "the returned text must be the text uv will read",
        );
        assert!(
            written.contains(&stub.to_string_lossy().to_string()),
            "the project uv reads must name the stand-in:\n{written}",
        );

        // 1. uv is pointed somewhere else, inside the project we own.
        assert_ne!(
            stub, &source,
            "uv must not be handed the source wheel itself",
        );
        assert!(
            stub.starts_with(&project),
            "the stand-in must live under the closure project, got {}",
            stub.display(),
        );
        // 2. and what it is pointed at is metadata, not payload.
        let source_bytes = std::fs::metadata(&source).unwrap().len();
        let stub_bytes = std::fs::metadata(stub).unwrap().len();
        assert!(
            stub_bytes * 50 < source_bytes,
            "the stand-in is {stub_bytes} B against a {source_bytes} B source -- it is \
             still carrying the payload uv would have to read",
        );
        // 3. the identity uv resolves on is unchanged.
        assert_eq!(
            stub.file_name(),
            source.file_name(),
            "the PEP 427 filename is part of the resolution (tags, name, version)",
        );
        let di = "isaacsim_extscache_kit-6.0.0.1.dist-info/METADATA";
        assert_eq!(
            zip_member_bytes(stub, di),
            zip_member_bytes(&source, di),
            "METADATA must reach uv byte-identical: it is the whole resolver input",
        );
        // 4. and the emitted project differs from the pre-stub one ONLY in
        //    the source paths.
        let with_stub = written.clone();
        let with_source = synthesize_pyproject(&req);
        assert_eq!(
            with_stub.replace(&stub.to_string_lossy().to_string(), "<SRC>"),
            with_source.replace(&source.to_string_lossy().to_string(), "<SRC>"),
            "stubbing may move the `[tool.uv.sources]` path and nothing else",
        );
        assert!(
            !with_stub.contains(&source.to_string_lossy().to_string()),
            "the emitted project still names the source wheel",
        );
        // 5. the caller's request is untouched: validation, conflict
        //    attribution and the wheel merge all keep the real path.
        assert_eq!(req.built_wheel_sources["isaacsim-extscache-kit"], source);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// The stand-in must be a self-consistent wheel: every `.dist-info`
    /// member carried over, and a `RECORD` describing exactly those and not
    /// the payload that was left behind.
    #[test]
    fn built_source_stub_carries_the_whole_dist_info_and_an_honest_record() {
        let scratch = stub_scratch("honest-record");
        let source = write_heavy_test_wheel(
            &scratch.join("store"),
            "isaacsim_extscache_physics",
            "6.0.0.1",
            &["numpy>=1.26"],
            1024 * 1024,
        );
        let stub_dir = scratch.join("stubs");
        std::fs::create_dir_all(&stub_dir).unwrap();
        let stub = write_built_source_stub_wheel(&stub_dir, &source).unwrap();

        let names: BTreeSet<String> =
            zip::ZipArchive::new(std::fs::File::open(&stub).unwrap())
                .unwrap()
                .file_names()
                .map(str::to_string)
                .collect();
        let di = "isaacsim_extscache_physics-6.0.0.1.dist-info";
        assert_eq!(
            names,
            BTreeSet::from([
                format!("{di}/METADATA"),
                format!("{di}/WHEEL"),
                format!("{di}/RECORD"),
            ]),
            "the stand-in must be exactly the dist-info, no payload and no gaps",
        );
        let record = String::from_utf8(zip_member_bytes(&stub, &format!("{di}/RECORD"))).unwrap();
        assert!(
            !record.contains("__init__.py"),
            "RECORD advertises payload the stand-in does not carry:\n{record}",
        );
        for member in [format!("{di}/METADATA"), format!("{di}/WHEEL")] {
            let bytes = zip_member_bytes(&stub, &member);
            let line = format!(
                "{member},sha256={},{}\n",
                crate::wheel_inject::sha256_base64_urlsafe_nopad(&bytes),
                bytes.len(),
            );
            assert!(
                record.contains(&line),
                "RECORD is missing the regenerated line for {member}:\n{record}",
            );
        }
        // retread's own reader must accept it as the same distribution.
        let from_source = crate::wheel::read_metadata(&source).unwrap();
        let from_stub = crate::wheel::read_metadata(&stub).unwrap();
        assert_eq!(
            (from_stub.name, from_stub.version, from_stub.requires_dist),
            (
                from_source.name,
                from_source.version,
                from_source.requires_dist
            ),
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// Stubbing is invisible to the child: same argv, same tracing mode,
    /// and a bundle with no built-wheel sources emits no stand-in at all.
    #[test]
    fn built_source_stubs_change_neither_the_child_argv_nor_bundles_without_sources() {
        let scratch = stub_scratch("argv");
        let project = scratch.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let mut bare = sample_request();
        bare.built_wheel_sources.clear();
        assert!(
            built_wheel_source_stub_request(&bare, &project)
                .unwrap()
                .is_none(),
            "a bundle with no path sources must not grow a stub directory",
        );
        assert!(
            !project.join(BUILT_SOURCE_STUB_DIR).exists(),
            "nothing to stand in for must mean nothing written",
        );

        // The lock argv is built from the project dir, not from the source
        // paths, so it must be identical either way -- and the child must
        // still be spawned Traced with the p6f filter.
        let args = build_lock_args(
            &project,
            "3.12",
            &["https://pypi.org/simple".to_string()],
            None,
            false,
            LockRelaxations::PASS_A,
        );
        let command = build_uv_closure_command_with(
            Path::new("uv"),
            &args,
            &project,
            &scratch.join("uv-cache"),
            UvChildTracing::Traced,
            None,
        );
        let command = command.as_std();
        let argv: Vec<String> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv.first().map(String::as_str), Some(UV_CHILD_VERBOSITY_FLAG));
        assert_eq!(argv.get(1).map(String::as_str), Some("lock"));
        assert!(
            !argv.iter().any(|a| a.contains(BUILT_SOURCE_STUB_DIR)),
            "the stand-in directory is a project detail and must never reach the argv: {argv:?}",
        );
        assert_eq!(
            uv_env_value(command, UV_CHILD_LOG_ENV).as_deref(),
            Some(OsStr::new(UV_CHILD_LOG_DEFAULT)),
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    fn target(py: &str, subdir: &str) -> WheelTarget {
        WheelTarget {
            python_version: py.to_string(),
            conda_subdir: subdir.to_string(),
            max_glibc: None,
        }
    }

    fn marker_target(py: &str, subdir: &str) -> MarkerEnvironment {
        crate::relax::marker_env_for(subdir, py).unwrap()
    }

    fn write_built_source_test_wheel(path: &Path, name: &str, version: &str) {
        write_built_source_test_wheel_with_payload(path, name, version, &[]);
    }

    fn write_built_source_test_wheel_with_payload(
        path: &Path,
        name: &str,
        version: &str,
        payload: &[u8],
    ) {
        use std::io::Write as _;

        let file = std::fs::File::create(path).unwrap();
        let mut archive = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        archive
            .start_file(
                format!("{}-{version}.dist-info/METADATA", name.replace('-', "_")),
                options,
            )
            .unwrap();
        archive
            .write_all(
                format!("Metadata-Version: 2.4\nName: {name}\nVersion: {version}\n\n").as_bytes(),
            )
            .unwrap();
        if !payload.is_empty() {
            archive.start_file("payload.bin", options).unwrap();
            archive.write_all(payload).unwrap();
        }
        archive.finish().unwrap();
    }

    fn mapped_name_map(entries: &[(&str, &str)]) -> NameMap {
        entries
            .iter()
            .map(|(pypi, conda)| {
                (
                    PypiKey::from_pypi(pypi),
                    CondaTarget::Mapped(CondaName::new(*conda)),
                )
            })
            .collect()
    }

    fn sample_request() -> UvClosureRequest {
        let mut conda_deps = BTreeMap::new();
        conda_deps.insert("pytorch-gpu".to_string(), "==2.10.0".to_string());
        conda_deps.insert("numpy".to_string(), ">=1.26,<3".to_string());
        conda_deps.insert("python".to_string(), "3.12.*".to_string());
        let name_map = mapped_name_map(&[("torch", "pytorch-gpu")]);
        let constraints = build_constraints(
            &conda_deps,
            &name_map,
            &Default::default(),
            "manifest",
            "default",
        );
        let mut built = BTreeMap::new();
        built.insert(
            "isaaclab".to_string(),
            PathBuf::from("wheels/isaaclab/isaaclab-2.0.0-py3-none-any.whl"),
        );
        UvClosureRequest {
            bundle: "isaac-pack-latest".to_string(),
            python_version: "3.12".to_string(),
            conda_subdir: "linux-64".to_string(),
            dependencies: vec![
                "isaacsim[all,extscache]==5.1.0".to_string(),
                "mujoco==3.5.0".to_string(),
            ],
            dependency_provenance: BTreeMap::new(),
            constraints,
            overrides: vec![
                "protobuf>=4".to_string(),
                format!("pywin32 ; {DROP_MARKER}"),
            ],
            no_emit_packages: vec!["numpy".to_string(), "torch".to_string()],
            index_urls: vec![
                "https://pypi.nvidia.com".to_string(),
                "https://pypi.org/simple/".to_string(),
            ],
            built_wheel_sources: built,
            explicit_pins: BTreeMap::new(),
            workspace_owned: WorkspaceOwnedPlan::default(),
            offline: false,
        }
    }

    // ---- ephemeral project synthesis ------------------------------------

    #[test]
    fn synthesize_pyproject_golden() {
        let req = sample_request();
        let got = synthesize_pyproject(&req);
        let want = r#"# Generated by pixi-build-retread (retread-resolver = "uv"). Do not edit.
[project]
name = "retread-closure-isaac-pack-latest"
version = "0"
requires-python = ">=3.12,<3.13"
dependencies = [
    "isaacsim[all,extscache]==5.1.0",
    "mujoco==3.5.0",
]

[tool.uv]
environments = ["python_version >= '3.12' and python_version < '3.13' and sys_platform == 'linux' and platform_machine == 'x86_64'"]
no-build = true
index-strategy = "unsafe-best-match"
prerelease = "if-necessary-or-explicit"
constraint-dependencies = [
    "numpy>=1.26,<3",
    "torch==2.10.0",
]
override-dependencies = [
    "protobuf>=4",
    "pywin32 ; python_version < '0'",
]

[[tool.uv.index]]
url = "https://pypi.nvidia.com"

[[tool.uv.index]]
url = "https://pypi.org/simple/"

[tool.uv.sources]
isaaclab = { path = "wheels/isaaclab/isaaclab-2.0.0-py3-none-any.whl" }
"#;
        assert_eq!(got, want);
        // And it must be valid TOML.
        toml::from_str::<toml::Value>(&got).expect("synthesized pyproject parses as TOML");
    }

    /// A direct-URL wheel (isaacsim-extscache-kit) that the handler pre-fetched
    /// into the content-addressed store is emitted as a BARE first-party
    /// requirement plus a `[tool.uv.sources]` `path =` source -- NOT as a
    /// `name @ https://...` direct-URL requirement. This is what makes uv read
    /// METADATA from a local seekable zip instead of downloading the whole
    /// no-store 5.9 GiB wheel on every lock.
    #[test]
    fn synthesize_pyproject_url_wheel_renders_path_source_not_direct_url() {
        let mut built = BTreeMap::new();
        built.insert(
            "isaacsim-extscache-kit".to_string(),
            PathBuf::from(
                "/store/deadbeef/isaacsim_extscache_kit-5.1.0-cp312-cp312-manylinux_2_34_x86_64.whl",
            ),
        );
        let req = UvClosureRequest {
            bundle: "isaac-pack-latest".to_string(),
            python_version: "3.12".to_string(),
            conda_subdir: "linux-64".to_string(),
            // Bare first-party requirement (the path source binds by name).
            dependencies: vec!["isaacsim-extscache-kit".to_string()],
            dependency_provenance: BTreeMap::new(),
            constraints: ConstraintSet::default(),
            overrides: vec![],
            no_emit_packages: vec![],
            index_urls: vec!["https://pypi.nvidia.com".to_string()],
            built_wheel_sources: built,
            explicit_pins: BTreeMap::new(),
            workspace_owned: WorkspaceOwnedPlan::default(),
            offline: false,
        };
        let got = synthesize_pyproject(&req);
        // No direct-URL requirement leaked into the closure project.
        assert!(
            !got.contains(" @ https://"),
            "url wheel must not be emitted as a direct-URL requirement:\n{got}"
        );
        // Bare requirement + local path source.
        assert!(got.contains("\"isaacsim-extscache-kit\","), "{got}");
        assert!(
            got.contains(
                "isaacsim-extscache-kit = { path = \"/store/deadbeef/\
                 isaacsim_extscache_kit-5.1.0-cp312-cp312-manylinux_2_34_x86_64.whl\" }"
            ),
            "{got}"
        );
        toml::from_str::<toml::Value>(&got).expect("synthesized pyproject parses as TOML");
    }

    #[test]
    fn built_wheel_ingress_rejects_wrong_name_and_metadata() {
        let tmp = std::env::temp_dir().join(format!(
            "retread-uv-built-ingress-{}-{}",
            std::process::id(),
            CLOSURE_META_TMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let wheel = tmp.join("evil-9.0-py3-none-any.whl");
        write_built_source_test_wheel(&wheel, "evil", "9.0");
        let mut req = sample_request();
        req.built_wheel_sources.clear();
        req.built_wheel_sources.insert("good".to_string(), wheel);
        let target = ResolutionTarget::from_parts("3.12", "linux-64", None);
        let error = validate_built_wheel_sources(&mut req, &target).unwrap_err();
        assert!(format!("{error:#}").contains("identity mismatch"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// C12 guard. `validate_built_wheel_sources` validates its sources on a
    /// bounded pool. The pool may not change one byte of what the serial loop
    /// produced, so this runs FOUR sources -- more than the pool's own width
    /// is allowed to collapse to one -- and compares both halves of the
    /// result against a reference folded by hand, in request order, from the
    /// same per-source function the workers call.
    ///
    /// Three non-vacuity arms, because a guard that cannot fail is a defect:
    /// the pool must actually have been entered (>1 worker over >1 unit);
    /// the comparison must be able to SEE a difference (one changed payload
    /// moves the fingerprint); and order must survive failure (with two bad
    /// sources, the error returned is the EARLIER one in request order,
    /// exactly as the serial loop bailed).
    #[test]
    fn built_wheel_source_pool_is_byte_identical_to_the_serial_fold() {
        use sha2::{Digest, Sha256};

        let tmp = std::env::temp_dir().join(format!(
            "retread-uv-built-pool-{}-{}",
            std::process::id(),
            CLOSURE_META_TMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let target = ResolutionTarget::from_parts("3.12", "linux-64", None);
        let names = ["alpha", "bravo", "charlie", "delta"];
        let mut paths = Vec::new();
        for (index, name) in names.iter().enumerate() {
            let wheel = tmp.join(format!("{name}-1.0-py3-none-any.whl"));
            write_built_source_test_wheel_with_payload(
                &wheel,
                name,
                "1.0",
                format!("payload-{index}").as_bytes(),
            );
            paths.push(wheel);
        }

        // NON-VACUITY 1: the pool branch is the one under test. With four
        // units and a width above one, `workers` is above one, so the serial
        // fallback inside the function is NOT what ran.
        assert!(
            BUILT_SOURCE_VALIDATION_PARALLELISM.min(names.len()) > 1,
            "this guard is vacuous unless more than one worker runs",
        );

        // The reference: the same per-source function, called one at a time,
        // in request (BTreeMap) order, folded exactly as the caller folds it.
        let mut reference_fingerprint = Sha256::new();
        reference_fingerprint.update(b"retread-built-wheel-sources-v1\0");
        let mut reference_sources = BTreeMap::new();
        for (name, path) in names.iter().zip(paths.iter()) {
            let source =
                validate_one_built_wheel_source(name, path, None, &target).expect("serial source");
            for value in [
                source.canonical_name.as_bytes(),
                source.path_text.as_bytes(),
                source.sha256.as_bytes(),
            ] {
                reference_fingerprint.update((value.len() as u64).to_be_bytes());
                reference_fingerprint.update(value);
            }
            reference_sources.insert((*name).to_string(), source.path);
        }
        let reference_fingerprint = format!("{:x}", reference_fingerprint.finalize());

        let mut pooled = sample_request();
        pooled.built_wheel_sources.clear();
        for (name, path) in names.iter().zip(paths.iter()) {
            pooled
                .built_wheel_sources
                .insert((*name).to_string(), path.clone());
        }
        let pooled_fingerprint = validate_built_wheel_sources(&mut pooled, &target).unwrap();
        assert_eq!(
            pooled_fingerprint, reference_fingerprint,
            "the pool must fold the same fingerprint as the serial reference",
        );
        assert_eq!(
            pooled.built_wheel_sources, reference_sources,
            "the pool must write back the same normalized sources",
        );

        // NON-VACUITY 2: the comparison can see a difference. Change one
        // source's bytes and the same comparison must now FAIL to match the
        // fingerprint recorded above.
        write_built_source_test_wheel_with_payload(&paths[2], names[2], "1.0", b"moved payload");
        let mut moved = sample_request();
        moved.built_wheel_sources.clear();
        for (name, path) in names.iter().zip(paths.iter()) {
            moved
                .built_wheel_sources
                .insert((*name).to_string(), path.clone());
        }
        let moved_fingerprint = validate_built_wheel_sources(&mut moved, &target).unwrap();
        assert_ne!(
            moved_fingerprint, reference_fingerprint,
            "a changed source payload must move the fingerprint; otherwise this guard proves nothing",
        );

        // NON-VACUITY 3: failure keeps request order. Two sources are wrong,
        // and the error must name the EARLIER one -- `bravo`, not `delta`.
        let bad_early = tmp.join("bravo-1.0-py3-none-any.whl");
        write_built_source_test_wheel_with_payload(&bad_early, "notbravo", "1.0", b"x");
        let bad_late = tmp.join("delta-1.0-py3-none-any.whl");
        write_built_source_test_wheel_with_payload(&bad_late, "notdelta", "1.0", b"y");
        let mut failing = sample_request();
        failing.built_wheel_sources.clear();
        for (name, path) in names.iter().zip(paths.iter()) {
            failing
                .built_wheel_sources
                .insert((*name).to_string(), path.clone());
        }
        let error = format!(
            "{:#}",
            validate_built_wheel_sources(&mut failing, &target).unwrap_err()
        );
        assert!(
            error.contains("notbravo"),
            "the first failing source in request order must be the reported one, got: {error}",
        );
        assert!(
            !error.contains("notdelta"),
            "a later failure must not win over an earlier one, got: {error}",
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn built_wheel_source_fingerprint_binds_exact_bytes() {
        let tmp = std::env::temp_dir().join(format!(
            "retread-uv-built-fingerprint-{}-{}",
            std::process::id(),
            CLOSURE_META_TMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let wheel = tmp.join("good-1.0-py3-none-any.whl");
        let target = ResolutionTarget::from_parts("3.12", "linux-64", None);

        write_built_source_test_wheel_with_payload(&wheel, "good", "1.0", b"first");
        let mut first = sample_request();
        first.built_wheel_sources.clear();
        first
            .built_wheel_sources
            .insert("good".to_string(), wheel.clone());
        let first_fingerprint = validate_built_wheel_sources(&mut first, &target).unwrap();

        write_built_source_test_wheel_with_payload(&wheel, "good", "1.0", b"second");
        let mut second = sample_request();
        second.built_wheel_sources.clear();
        second
            .built_wheel_sources
            .insert("good".to_string(), wheel.clone());
        let second_fingerprint = validate_built_wheel_sources(&mut second, &target).unwrap();
        assert_ne!(first_fingerprint, second_fingerprint);
        assert_eq!(
            second.built_wheel_sources["good"],
            std::fs::canonicalize(&wheel).unwrap(),
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 811be1f's memo must still fire on top of p6a's single-pass strict read:
    /// re-validating UNCHANGED sources must not touch the payload at all.
    /// Counted with the same path-keyed full-hash probe p6a's guard uses --
    /// the only instrument that sees the read. A memo that stopped firing
    /// would show a second pass here.
    #[test]
    fn built_source_validation_memo_still_skips_the_strict_read() {
        let needle = format!(
            "retread-uv-built-memo-{}-{}",
            std::process::id(),
            CLOSURE_META_TMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        );
        let tmp = std::env::temp_dir().join(&needle);
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let wheel = tmp.join("good-1.0-py3-none-any.whl");
        write_built_source_test_wheel_with_payload(&wheel, "good", "1.0", b"memoized payload");
        let target = ResolutionTarget::from_parts("3.12", "linux-64", None);

        let mut first = sample_request();
        first.built_wheel_sources.clear();
        first
            .built_wheel_sources
            .insert("good".to_string(), wheel.clone());
        let first_fingerprint = validate_built_wheel_sources(&mut first, &target).unwrap();
        let after_first = crate::wheel::full_hash_probe::hashes_for(&needle);
        assert_eq!(
            after_first.len(),
            1,
            "the cold validation reads the payload exactly once, got {after_first:?}",
        );
        assert_eq!(after_first[0].2, "wheel::read_metadata_strict");

        // Same bytes, same (len, mtime): the memo key must hit.
        let mut second = sample_request();
        second.built_wheel_sources.clear();
        second
            .built_wheel_sources
            .insert("good".to_string(), wheel.clone());
        let second_fingerprint = validate_built_wheel_sources(&mut second, &target).unwrap();
        assert_eq!(first_fingerprint, second_fingerprint);
        assert_eq!(
            second.built_wheel_sources["good"],
            std::fs::canonicalize(&wheel).unwrap(),
            "a memo hit must leave the normalized sources a full run would have written",
        );
        let after_second = crate::wheel::full_hash_probe::hashes_for(&needle);
        println!(
            "p6a: memo check -- payload passes after cold={} after warm={}",
            after_first.len(),
            after_second.len(),
        );
        assert_eq!(
            after_second.len(),
            1,
            "a memo hit must not re-read the payload, got {after_second:?}",
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn invalid_python_target_fails_before_project_or_cache_mutation() {
        let tmp = std::env::temp_dir().join(format!(
            "retread-uv-invalid-target-{}-{}",
            std::process::id(),
            CLOSURE_META_TMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let project = tmp.join("project");
        let cache = tmp.join("cache");
        let mut req = sample_request();
        req.python_version = "3".to_string();
        let error = compute_closure(
            &req,
            &project,
            &cache,
            None,
            crate::config::SdistBuildPolicy::Never,
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("MAJOR.MINOR"));
        assert!(!project.exists());
        assert!(!cache.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn successful_uv_command_closes_stdin_and_captures_output() {
        let tmp = std::env::temp_dir().join(format!(
            "retread-uv-success-stdio-{}-{}",
            std::process::id(),
            CLOSURE_META_TMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let project = tmp.join("project");
        let cache = tmp.join("cache");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        let args = vec![
            "-c".to_string(),
            "if IFS= read -r _; then exit 97; fi; printf success-out; printf success-err >&2"
                .to_string(),
        ];

        let output = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run_uv_closure_command(
                Path::new("/bin/sh"),
                &args,
                &project,
                &cache,
                UvChildTracing::Bare,
                "test-bundle",
            ),
        )
        .await
        .expect("uv command hung waiting for inherited stdin")
        .unwrap();

        assert!(output.status.success());
        assert_eq!(output.stdout, b"success-out");
        assert_eq!(output.stderr, b"success-err");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_uv_command_returns_status_and_captured_stderr() {
        let tmp = std::env::temp_dir().join(format!(
            "retread-uv-failure-stdio-{}-{}",
            std::process::id(),
            CLOSURE_META_TMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let project = tmp.join("project");
        let cache = tmp.join("cache");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        let args = vec![
            "-c".to_string(),
            "printf failure-out; printf 'has no wheels with a matching platform tag (e.g., manylinux_2_34_x86_64)' >&2; exit 42"
                .to_string(),
        ];

        let output = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run_uv_closure_command(
                Path::new("/bin/sh"),
                &args,
                &project,
                &cache,
                UvChildTracing::Bare,
                "test-bundle",
            ),
        )
        .await
        .expect("failed uv command did not return")
        .unwrap();

        assert!(!output.status.success());
        assert_eq!(output.status.code(), Some(42));
        assert_eq!(output.stdout, b"failure-out");
        assert_eq!(
            output.stderr,
            b"has no wheels with a matching platform tag (e.g., manylinux_2_34_x86_64)"
        );
        assert!(crate::installer::is_platform_tag_conflict(
            String::from_utf8_lossy(&output.stderr).as_ref()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // -- child-uv tracing (p6f) ------------------------------------------
    //
    // The 499.2 s `isaac-pack-latest` closure call of job 5656622 wrote not
    // one datable row: the child's output was piped and read only at exit.
    // These guards hold the two properties that made it readable — the
    // child's stderr reaches retread's log AS IT IS WRITTEN, and the
    // conflict parser still receives every byte of it.

    fn uv_child_test_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "retread-{label}-{}-{}",
            std::process::id(),
            CLOSURE_META_TMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }

    /// Write an executable stand-in for uv whose stderr the test controls.
    #[cfg(unix)]
    fn write_fake_uv(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-uv.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Log writer that keeps the moment retread wrote each row, so a test can
    /// tell "streamed as it arrived" from "flushed in one burst at exit".
    #[cfg(unix)]
    struct StampedLogWriter(std::sync::Arc<std::sync::Mutex<Vec<(std::time::Instant, String)>>>);

    #[cfg(unix)]
    impl std::io::Write for StampedLogWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().push((
                std::time::Instant::now(),
                String::from_utf8_lossy(bytes).into_owned(),
            ));
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Drive `body` on a current-thread runtime under a DEBUG subscriber that
    /// stamps rows the way the production one does, returning every row with
    /// the instant retread emitted it.
    #[cfg(unix)]
    fn with_stamped_debug_log<F: std::future::Future>(
        body: F,
    ) -> (F::Output, Vec<(std::time::Instant, String)>) {
        let rows = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer({
                let rows = std::sync::Arc::clone(&rows);
                move || StampedLogWriter(std::sync::Arc::clone(&rows))
            })
            .finish();
        let value = tracing::subscriber::with_default(subscriber, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("building the test runtime")
                .block_on(body)
        });
        let rows = rows.lock().unwrap().clone();
        (value, rows)
    }

    #[cfg(unix)]
    fn prefixed_rows<'a>(
        rows: &'a [(std::time::Instant, String)],
        bundle: &str,
    ) -> Vec<&'a (std::time::Instant, String)> {
        let prefix = format!("uv[bundle={bundle} pid=");
        rows.iter().filter(|(_, t)| t.contains(&prefix)).collect()
    }

    #[cfg(unix)]
    #[test]
    fn uv_child_stderr_reaches_the_backend_log_as_the_child_writes_it() {
        let tmp = uv_child_test_dir("uv-child-stream");
        let project = tmp.join("project");
        let cache = tmp.join("cache");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        // Five rows spread over ~1 s, then the conflict line the installer's
        // classifier reads, then a non-zero exit.
        let fake_uv = write_fake_uv(
            &tmp,
            "i=1\n\
             while [ $i -le 5 ]; do echo \"DEBUG fake-uv row $i\" >&2; sleep 0.2; i=$((i+1)); done\n\
             echo 'x has no wheels with a matching platform tag (e.g., manylinux_2_34_x86_64)' >&2\n\
             exit 3\n",
        );

        let project_for_child = project.clone();
        let cache_for_child = cache.clone();
        let (output, rows) = with_stamped_debug_log(async move {
            run_uv_closure_command(
                &fake_uv,
                &["lock".to_string()],
                &project_for_child,
                &cache_for_child,
                UvChildTracing::Traced,
                "fake-bundle",
            )
            .await
            .expect("the fake uv child must be waited on cleanly")
        });

        assert_eq!(output.status.code(), Some(3));

        // 1. The error path still sees the COMPLETE stderr.
        let stderr = String::from_utf8(output.stderr.clone()).unwrap();
        for row in 1..=5 {
            assert!(
                stderr.contains(&format!("DEBUG fake-uv row {row}")),
                "streaming must not consume the captured stderr the conflict \
                 parser reads; row {row} is missing from {stderr:?}",
            );
        }
        assert!(
            crate::installer::is_platform_tag_conflict(&stderr),
            "the conflict classifier must still receive the child's full stderr",
        );

        // 2. Every line reached retread's log, prefixed and timestamped.
        let streamed = prefixed_rows(&rows, "fake-bundle");
        assert_eq!(
            streamed.len(),
            6,
            "every child stderr line must be echoed once; got {:#?}",
            streamed.iter().map(|(_, t)| t).collect::<Vec<_>>(),
        );
        for (_, text) in &streamed {
            let stamp = text.split_whitespace().next().unwrap_or_default();
            assert!(
                stamp.contains('T') && stamp.contains('-'),
                "each echoed row must carry retread's own timestamp (uv prints \
                 none of its own); row was {text:?}",
            );
        }

        // 3. The stamps are monotone AND spread across the child's lifetime.
        //    Reading the pipe at exit would land all six inside one burst.
        for pair in streamed.windows(2) {
            assert!(
                pair[1].0 >= pair[0].0,
                "echoed rows must be non-decreasing in time",
            );
        }
        let spread = streamed
            .last()
            .unwrap()
            .0
            .duration_since(streamed.first().unwrap().0);
        assert!(
            spread >= std::time::Duration::from_millis(500),
            "the child spent ~1 s writing these rows, so they must reach the \
             log ~1 s apart; a {spread:?} spread means the stderr was buffered \
             to exit and the WHEN is lost again",
        );

        // 4. The bench row names the call.
        let bench = rows
            .iter()
            .find(|(_, t)| t.contains("bench: uv_closure_child"))
            .map(|(_, t)| t.clone())
            .expect("the child call must emit its bench span");
        assert!(bench.contains("exit_code=3"), "bench row was {bench:?}");
        assert!(bench.contains("lines=6"), "bench row was {bench:?}");
        assert!(bench.contains("elapsed_ms="), "bench row was {bench:?}");
        assert!(
            bench.contains("last_stderr=x has no wheels"),
            "the bench row must carry the child's last stderr line; was {bench:?}",
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn uv_child_stderr_echo_is_capped_per_line_and_per_call() {
        let tmp = uv_child_test_dir("uv-child-caps");
        let project = tmp.join("project");
        let cache = tmp.join("cache");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        let long = "x".repeat(300);
        let fake_uv = write_fake_uv(
            &tmp,
            &format!(
                "echo '{long}' >&2\n\
                 i=2\n\
                 while [ $i -le 5 ]; do echo \"row $i\" >&2; i=$((i+1)); done\n",
            ),
        );

        let project_for_child = project.clone();
        let cache_for_child = cache.clone();
        let (output, rows) = with_stamped_debug_log(async move {
            run_uv_closure_command_with_caps(
                &fake_uv,
                &["lock".to_string()],
                &project_for_child,
                &cache_for_child,
                UvChildTracing::Traced,
                "capped-bundle",
                UvChildStreamCaps {
                    line_bytes: 32,
                    lines: 2,
                },
            )
            .await
            .expect("the fake uv child must be waited on cleanly")
        });

        // The CAPTURE is never capped: all five lines, the long one whole.
        let stderr = String::from_utf8(output.stderr.clone()).unwrap();
        assert!(
            stderr.contains(&long),
            "the per-line cap must bound the ECHO only; the captured stderr \
             the parser reads must keep the whole line",
        );
        for row in 2..=5 {
            assert!(stderr.contains(&format!("row {row}")), "stderr {stderr:?}");
        }

        let streamed = prefixed_rows(&rows, "capped-bundle");
        assert_eq!(
            streamed.len(),
            2,
            "the per-call budget must stop the echo at 2 rows; got {:#?}",
            streamed.iter().map(|(_, t)| t).collect::<Vec<_>>(),
        );
        assert!(
            !streamed[0].1.contains(&long) && streamed[0].1.contains("… [+268 bytes]"),
            "the long row must be truncated to the cap and say what was cut; \
             row was {:?}",
            streamed[0].1,
        );
        let overflow = rows
            .iter()
            .find(|(_, t)| t.contains("child stderr echo hit its per-call budget"))
            .map(|(_, t)| t.clone())
            .expect("dropping echo rows silently is the defect this cap creates");
        assert!(
            overflow.contains("suppressed=3") && overflow.contains("budget=2"),
            "the overflow notice must count what it dropped; was {overflow:?}",
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn traced_uv_child_gets_a_verbosity_flag_and_a_log_filter() {
        let argv = |command: &tokio::process::Command| -> Vec<String> {
            command
                .as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let build = |mode, inherited| {
            build_uv_closure_command_with(
                Path::new("uv"),
                &["lock".to_string()],
                Path::new("/tmp"),
                Path::new("/tmp/uv-cache"),
                mode,
                inherited,
            )
        };

        // No caller filter -> retread's own, and the flag before the
        // subcommand (uv's verbosity flag is global).
        let default = build(UvChildTracing::Traced, None);
        assert_eq!(
            argv(&default),
            vec![UV_CHILD_VERBOSITY_FLAG.to_string(), "lock".to_string()],
        );
        let filter = uv_env_value(default.as_std(), UV_CHILD_LOG_ENV)
            .expect("a traced child must carry a log filter of its own");
        let filter = filter.to_string_lossy().into_owned();
        for target in ["uv_resolver=debug", "uv_client=debug", "uv_distribution=debug"] {
            assert!(
                filter.contains(target),
                "the filter must name {target} -- uv_client's request rows are \
                 what separate FETCHING from THINKING; was {filter:?}",
            );
        }

        // A caller who declared one keeps it, verbatim.
        let declared = build(
            UvChildTracing::Traced,
            Some(OsString::from("uv_client=trace")),
        );
        assert_eq!(
            uv_env_value(declared.as_std(), UV_CHILD_LOG_ENV),
            Some(OsString::from("uv_client=trace")),
        );

        // An empty declaration is not a declaration.
        let emptied = build(UvChildTracing::Traced, Some(OsString::new()));
        assert_eq!(
            uv_env_value(emptied.as_std(), UV_CHILD_LOG_ENV),
            Some(OsString::from(UV_CHILD_LOG_DEFAULT)),
        );

        // A bare child is spawned exactly as asked.
        let bare = build(UvChildTracing::Bare, Some(OsString::from("uv_client=trace")));
        assert_eq!(argv(&bare), vec!["lock".to_string()]);
        assert_eq!(uv_env_value(bare.as_std(), UV_CHILD_LOG_ENV), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_spawned_child_process_really_runs_with_the_uv_log_filter() {
        let tmp = uv_child_test_dir("uv-child-env");
        let project = tmp.join("project");
        let cache = tmp.join("cache");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        let fake_uv = write_fake_uv(&tmp, "echo \"RUST_LOG=$RUST_LOG argv=$*\" >&2\n");
        // Whatever this test process inherited is what the child must get,
        // and retread's default only when there is nothing to inherit.
        let expected = uv_child_log_filter(std::env::var_os(UV_CHILD_LOG_ENV))
            .to_string_lossy()
            .into_owned();

        let project_for_child = project.clone();
        let cache_for_child = cache.clone();
        let (output, _rows) = with_stamped_debug_log(async move {
            run_uv_closure_command(
                &fake_uv,
                &["lock".to_string()],
                &project_for_child,
                &cache_for_child,
                UvChildTracing::Traced,
                "env-bundle",
            )
            .await
            .expect("the fake uv child must be waited on cleanly")
        });

        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains(&format!("RUST_LOG={expected}")),
            "the child process env must carry the filter; it printed {stderr:?}",
        );
        assert!(
            stderr.contains("argv=-v lock"),
            "the child must be invoked with the verbosity flag first; it \
             printed {stderr:?}",
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_uv_command_kills_the_complete_process_group() {
        let tmp = std::env::temp_dir().join(format!(
            "retread-uv-cancel-group-{}-{}",
            std::process::id(),
            CLOSURE_META_TMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let project = tmp.join("project");
        let cache = tmp.join("cache");
        let started = tmp.join("started");
        let finished = tmp.join("finished");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        let args = vec![
            "-c".to_string(),
            "touch \"$1\"; sleep 1; touch \"$2\"".to_string(),
            "retread-cancel-test".to_string(),
            started.display().to_string(),
            finished.display().to_string(),
        ];
        let project_for_task = project.clone();
        let cache_for_task = cache.clone();
        let task = tokio::spawn(async move {
            run_uv_closure_command(
                Path::new("/bin/sh"),
                &args,
                &project_for_task,
                &cache_for_task,
                UvChildTracing::Bare,
                "test-bundle",
            )
            .await
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !started.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(started.exists(), "test uv process never started");
        task.abort();
        let join_error = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("cancelled uv command did not return")
            .unwrap_err();
        assert!(join_error.is_cancelled());
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        assert!(
            !finished.exists(),
            "a descendant survived cancellation and mutated project state"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn synthesize_pyproject_noarch_keeps_python_environments() {
        // Unknown subdir: the platform clause is dropped but the python
        // clause still restricts universal resolution.
        let mut req = sample_request();
        req.conda_subdir = "noarch".to_string();
        let got = synthesize_pyproject(&req);
        assert!(
            got.contains(
                "environments = [\"python_version >= '3.12' and python_version < '3.13'\"]"
            )
        );
        assert!(got.contains("no-build = true"));
    }

    #[test]
    fn synthesize_pyproject_unparseable_python_falls_back() {
        let mut req = sample_request();
        req.python_version = "weird".to_string();
        let got = synthesize_pyproject(&req);
        assert!(got.contains("requires-python = \"==weird.*\""));
        // Platform-only marker; no python clause.
        assert!(got.contains(
            "environments = [\"sys_platform == 'linux' and platform_machine == 'x86_64'\"]"
        ));
    }

    #[test]
    fn synthesize_pyproject_sets_prerelease_policy() {
        let got = synthesize_pyproject(&sample_request());
        assert!(got.contains("prerelease = \"if-necessary-or-explicit\""));
    }

    #[test]
    fn python_minor_bounds_matrix() {
        assert_eq!(
            python_minor_bounds("3.12"),
            Some(("3.12".to_string(), "3.13".to_string()))
        );
        // Patch component is ignored; only the minor is bounded.
        assert_eq!(
            python_minor_bounds("3.10.14"),
            Some(("3.10".to_string(), "3.11".to_string()))
        );
        assert_eq!(
            python_minor_bounds("3.9"),
            Some(("3.9".to_string(), "3.10".to_string()))
        );
        assert_eq!(python_minor_bounds("3"), None);
        assert_eq!(python_minor_bounds("weird"), None);
        assert_eq!(python_minor_bounds(""), None);
        for malformed in ["3.11.", "3.11rc1", "3.11.0.1", " 3.11", "3.11.*"] {
            assert_eq!(
                python_minor_bounds(malformed),
                None,
                "malformed Python target `{malformed}` must fail closed"
            );
        }
    }

    #[test]
    fn environment_marker_matrix() {
        assert_eq!(
            environment_marker("3.12", "linux-64").as_deref(),
            Some(
                "python_version >= '3.12' and python_version < '3.13' \
                 and sys_platform == 'linux' and platform_machine == 'x86_64'"
            )
        );
        assert_eq!(
            environment_marker("3.11", "osx-arm64").as_deref(),
            Some(
                "python_version >= '3.11' and python_version < '3.12' \
                 and sys_platform == 'darwin' and platform_machine == 'arm64'"
            )
        );
        assert_eq!(
            environment_marker("3.12", "win-64").as_deref(),
            Some(
                "python_version >= '3.12' and python_version < '3.13' \
                 and sys_platform == 'win32' and platform_machine == 'AMD64'"
            )
        );
        // noarch keeps the python clause.
        assert_eq!(
            environment_marker("3.12", "noarch").as_deref(),
            Some("python_version >= '3.12' and python_version < '3.13'")
        );
        // Unknown python keeps the platform clause.
        assert_eq!(
            environment_marker("weird", "linux-64").as_deref(),
            Some("sys_platform == 'linux' and platform_machine == 'x86_64'")
        );
        // Neither half known: omitted.
        assert_eq!(environment_marker("weird", "noarch"), None);
    }

    // ---- built-in Windows-only drop injection ----------------------------

    #[test]
    fn built_in_win_only_injected_on_linux_without_pack_drop_deps() {
        // (a) A linux-64 closure with NO pack drop-deps still injects the
        // built-in shims. Assert the marker override is present for both
        // idna-ssl and pywin32, and that it renders into the pyproject.
        let names = built_in_win_only_to_inject("linux-64", |_| false, &[], &[]);
        assert!(names.contains(&"idna-ssl"), "idna-ssl injected: {names:?}");
        assert!(names.contains(&"pywin32"), "pywin32 injected: {names:?}");
        assert_eq!(names, crate::config::BUILT_IN_WIN_ONLY.to_vec());

        // End-to-end: the injected override lines render as unmatchable
        // markers in the synthesized project.
        let mut req = sample_request();
        req.overrides = names
            .iter()
            .map(|n| format!("{n} ; {DROP_MARKER}"))
            .collect();
        let got = synthesize_pyproject(&req);
        assert!(got.contains("\"idna-ssl ; python_version < '0'\""), "{got}");
        assert!(got.contains("\"pywin32 ; python_version < '0'\""), "{got}");
    }

    #[test]
    fn built_in_win_only_injects_none_on_windows() {
        // (b) win-64 (and the other win subdirs) inject nothing — the
        // shims are legitimate there.
        assert!(built_in_win_only_to_inject("win-64", |_| false, &[], &[]).is_empty());
        assert!(built_in_win_only_to_inject("win-32", |_| false, &[], &[]).is_empty());
        assert!(built_in_win_only_to_inject("win-arm64", |_| false, &[], &[]).is_empty());
    }

    #[test]
    fn built_in_win_only_user_override_suppresses_injection() {
        // (c) A user override for one of the names suppresses just that
        // name; the others still inject.
        let overridden = |name: &str| name == "pywin32";
        let names = built_in_win_only_to_inject("linux-64", overridden, &[], &[]);
        assert!(
            !names.contains(&"pywin32"),
            "override must suppress pywin32: {names:?}"
        );
        assert!(
            names.contains(&"idna-ssl"),
            "un-overridden names still inject: {names:?}"
        );
    }

    #[test]
    fn built_in_win_only_coexists_with_pack_drop_deps() {
        // (d) A pack that ALREADY drops one built-in (in any name form,
        // e.g. underscore) does not get a duplicate; a non-built-in
        // drop-dep is untouched and the remaining built-ins still inject.
        let drops = vec!["pywin32".to_string(), "some_other_pkg".to_string()];
        let names = built_in_win_only_to_inject("linux-64", |_| false, &drops, &[]);
        assert!(
            !names.contains(&"pywin32"),
            "already-dropped built-in must not duplicate: {names:?}"
        );
        assert!(names.contains(&"idna-ssl"), "{names:?}");

        // Non-canonical form of an already-dropped built-in is deduped too.
        let drops2 = vec!["idna_ssl".to_string()];
        let names2 = built_in_win_only_to_inject("linux-64", |_| false, &drops2, &[]);
        assert!(
            !names2.contains(&"idna-ssl"),
            "canonicalized dedupe against idna_ssl failed: {names2:?}"
        );
    }

    #[test]
    fn built_in_win_only_first_party_root_suppresses_injection() {
        // (e) A user who declares one of the built-in names as an explicit
        // TOP-LEVEL (first-party) root requirement wants it resolved
        // deliberately -- the injected graph-wide marker must NOT suppress
        // it. Just that name is skipped; the other built-ins still inject.
        let first_party = vec!["idna-ssl".to_string()];
        let names = built_in_win_only_to_inject("linux-64", |_| false, &[], &first_party);
        assert!(
            !names.contains(&"idna-ssl"),
            "first-party root must suppress idna-ssl injection: {names:?}"
        );
        assert!(
            names.contains(&"pywin32"),
            "un-declared built-ins still inject: {names:?}"
        );

        // Non-canonical form of the first-party name is deduped too.
        let first_party2 = vec!["idna_ssl".to_string()];
        let names2 = built_in_win_only_to_inject("linux-64", |_| false, &[], &first_party2);
        assert!(
            !names2.contains(&"idna-ssl"),
            "canonicalized dedupe against first-party idna_ssl failed: {names2:?}"
        );
    }

    // ---- constraint generation + provenance ------------------------------

    #[test]
    fn conda_spec_to_pep440_matrix() {
        assert_eq!(conda_spec_to_pep440("==1.2.3").as_deref(), Some("==1.2.3"));
        assert_eq!(
            conda_spec_to_pep440(">=1.2,<2").as_deref(),
            Some(">=1.2,<2")
        );
        assert_eq!(conda_spec_to_pep440("~=2.1").as_deref(), Some("~=2.1"));
        assert_eq!(conda_spec_to_pep440("1.2.*").as_deref(), Some("==1.2.*"));
        assert_eq!(conda_spec_to_pep440("1.2").as_deref(), Some("==1.2.*"));
        assert_eq!(conda_spec_to_pep440("=1.2").as_deref(), Some("==1.2.*"));
        assert_eq!(conda_spec_to_pep440("*"), None);
        assert_eq!(conda_spec_to_pep440(""), None);
        // build strings / alternations are conda-only: skipped
        assert_eq!(conda_spec_to_pep440("2.1.0 py312_0"), None);
        assert_eq!(conda_spec_to_pep440("1.2|1.3"), None);
    }

    #[test]
    fn build_constraints_maps_names_and_records_provenance() {
        let mut conda_deps = BTreeMap::new();
        conda_deps.insert("pytorch-gpu".into(), "==2.10.0".into());
        conda_deps.insert("Py-OpenCV".into(), "4.10.*".into());
        conda_deps.insert("python".into(), "3.12.*".into()); // skipped
        conda_deps.insert("python_abi".into(), "3.12".into()); // skipped
        conda_deps.insert("__glibc".into(), ">=2.28".into()); // skipped
        conda_deps.insert("scipy".into(), "*".into()); // unrepresentable spec

        let name_map = mapped_name_map(&[
            ("torch", "pytorch-gpu"),
            ("opencv-python-headless", "py-opencv"),
        ]);

        let set = build_constraints(
            &conda_deps,
            &name_map,
            &Default::default(),
            "manifest",
            "default",
        );
        assert_eq!(
            set.constraints,
            vec![
                "opencv-python-headless==4.10.*".to_string(),
                "torch==2.10.0".to_string(),
            ]
        );
        let torch = &set.provenance["torch"];
        assert_eq!(torch.constraint, "torch==2.10.0");
        assert_eq!(torch.conda_name, "pytorch-gpu");
        assert_eq!(torch.conda_version, "==2.10.0");
        assert_eq!(torch.source, "manifest");
        assert_eq!(torch.env, "default");
        assert_eq!(torch.provenance, Provenance::UvConstraint);
        // conda name with no mapping would fall back to identity; the
        // skipped ones must not appear at all.
        assert!(!set.provenance.contains_key("python"));
        assert!(!set.provenance.contains_key("scipy"));

        // provenance JSON round-trips with the spec's field names
        let json = provenance_json(&set).unwrap();
        assert!(json.contains("\"conda_name\": \"pytorch-gpu\""));
        assert!(json.contains("\"conda_version\": \"==2.10.0\""));
    }

    #[test]
    fn deps_from_floor_is_advisory_after_effective_input_bridge() {
        let mut req = sample_request();
        req.dependencies.push("setuptools==69.5.1".to_string());
        req.dependency_provenance
            .insert("setuptools".to_string(), Provenance::DepsFromRelaxed);
        let line = "starlette>=0.49.1".to_string();
        req.constraints.constraints.push(line.clone());
        req.constraints.provenance.insert(
            "starlette".to_string(),
            ConstraintProvenance {
                constraint: line,
                conda_name: "starlette".to_string(),
                conda_version: ">=0.49.1".to_string(),
                source: "deps-from-conda-advisory".to_string(),
                env: "default".to_string(),
                provenance: Provenance::DepsFromRelaxed,
            },
        );

        let effective = effective_auto_route_input_requirements(&req).unwrap();
        assert!(
            effective["mujoco"]
                .iter()
                .any(|input| input.provenance == Provenance::UvRoot)
        );
        assert!(
            effective["torch"]
                .iter()
                .any(|input| input.provenance == Provenance::UvConstraint)
        );
        assert!(
            effective["starlette"]
                .iter()
                .any(|input| input.provenance == Provenance::DepsFromRelaxed)
        );
        let deps_from_root = effective["setuptools"]
            .iter()
            .find(|input| input.provenance == Provenance::DepsFromRelaxed)
            .expect("exact deps-from root must retain typed provenance");
        assert_eq!(
            deps_from_root.specifiers, ">=69.5.1",
            "the exact uv selection input must cross the typed boundary as an advisory floor"
        );
        assert!(
            effective["protobuf"]
                .iter()
                .any(|input| input.provenance == Provenance::UvOverride)
        );

        let routed = effective["starlette"]
            .iter()
            .find(|input| input.provenance == Provenance::DepsFromRelaxed)
            .expect("deps-from requirement must survive the routing bridge");
        let constraints = vec![
            crate::constraint::Constraint {
                specifiers: routed.specifiers.parse().unwrap(),
                provenance: routed.effective_provenance(),
                source: routed.source.clone(),
                origin_id: crate::constraint::ConstraintOriginId::from_parts(
                    "uv-closure-test-route-input",
                    ["starlette", routed.specifiers.as_str()],
                ),
            },
            crate::constraint::Constraint {
                specifiers: ">=0.40,<0.46".parse().unwrap(),
                provenance: Provenance::IndexWheelMetadata,
                source: "index wheel `fastapi` Requires-Dist".to_string(),
                origin_id: crate::constraint::ConstraintOriginId::from_parts(
                    "uv-closure-test-wheel-requirement",
                    ["fastapi", "starlette", ">=0.40,<0.46"],
                ),
            },
        ];
        let finalized = crate::constraint::finalize(&PypiKey::from_pypi("starlette"), &constraints)
            .expect("deps-from floor must yield after crossing the routing bridge");
        assert!(finalized.contains(&"0.45.3".parse().unwrap()));
        assert!(!finalized.contains(&"0.49.1".parse().unwrap()));
    }

    #[test]
    fn legacy_auto_route_input_roles_bridge_missing_provenance() {
        let legacy_constraint: AutoRouteInputRequirement =
            serde_json::from_str(r#"{"specifiers":">=1","source":"legacy","role":"constraint"}"#)
                .unwrap();
        assert_eq!(legacy_constraint.provenance, Provenance::IndexWheelMetadata);
        assert_eq!(
            legacy_constraint.effective_provenance(),
            Provenance::UvConstraint
        );

        let legacy_override: AutoRouteInputRequirement =
            serde_json::from_str(r#"{"specifiers":"==2","source":"legacy","role":"override"}"#)
                .unwrap();
        assert_eq!(
            legacy_override.effective_provenance(),
            Provenance::UvOverride
        );

        let explicit_advisory = AutoRouteInputRequirement {
            specifiers: ">=3".to_string(),
            source: "typed".to_string(),
            provenance: Provenance::DepsFromRelaxed,
            role: AutoRouteInputRole::Constraint,
        };
        assert_eq!(
            explicit_advisory.effective_provenance(),
            Provenance::DepsFromRelaxed,
            "an explicit typed provenance must not be reclassified from its legacy role"
        );
    }

    #[test]
    fn legacy_constraint_provenance_defaults_to_index_metadata() {
        let raw = r#"{
            "constraint":"torch==2.10.0",
            "conda_name":"pytorch-gpu",
            "conda_version":"==2.10.0",
            "source":"manifest",
            "env":"default"
        }"#;
        let legacy: ConstraintProvenance = serde_json::from_str(raw).unwrap();
        assert_eq!(legacy.provenance, Provenance::IndexWheelMetadata);

        let raw_set = format!(
            r#"{{
                "constraints":["torch==2.10.0"],
                "provenance":{{"torch":{raw}}}
            }}"#
        );
        let legacy_set: ConstraintSet = serde_json::from_str(&raw_set).unwrap();
        assert_eq!(
            legacy_set.provenance["torch"].provenance,
            Provenance::IndexWheelMetadata
        );
    }

    /// Run-38 fix: a pack with NO `retread-name-map` of its own must
    /// still map a hand-written accelerator meta-package pin
    /// (`pytorch-gpu ==2.7.0`) to the pypi name uv resolves (`torch`)
    /// via the parselmouth-backed global map -- previously the identity
    /// fallback emitted an inert `pytorch-gpu==2.7.0` constraint and uv
    /// free-picked torch 2.10, whose auto-routed `pytorch >=2.10.0,<3`
    /// emission excluded every cp311 torchaudio-2.7.0 conda build.
    #[test]
    fn build_constraints_global_map_maps_meta_package_to_pypi_name() {
        let mut conda_deps = BTreeMap::new();
        conda_deps.insert("pytorch-gpu".to_string(), "==2.7.0".to_string());
        let mut global: crate::handler::PypiToCondaMap = Default::default();
        global.insert(
            "torch".to_string(),
            vec!["pytorch".to_string(), "pytorch-gpu".to_string()],
        );
        let set = build_constraints(
            &conda_deps,
            &BTreeMap::new(),
            &global,
            "manifest",
            "consuming-envs",
        );
        assert_eq!(set.constraints, vec!["torch==2.7.0".to_string()]);
        assert_eq!(set.provenance["torch"].conda_name, "pytorch-gpu");

        // The pack's own name map still wins over the global one.
        let pack_map = mapped_name_map(&[("my-torch", "pytorch-gpu")]);
        let set2 = build_constraints(
            &conda_deps,
            &pack_map,
            &global,
            "manifest",
            "consuming-envs",
        );
        assert_eq!(set2.constraints, vec!["my-torch==2.7.0".to_string()]);
    }

    /// The cuda-bindings incident, at the unit level: a workspace whose
    /// consuming env pins `cuda-version ==12.9` must synthesize a
    /// `cuda-bindings>=12,<13` cap (and `cuda-python`, the other tracked
    /// family) so uv never independently resolves a cuda-13-line release
    /// whose conda variant the auto-route co-install check would later
    /// have to un-route.
    #[test]
    fn cuda_family_constraints_caps_tracked_families_to_env_major() {
        let major = cuda_major_from_specs(&["==12.9".to_string()]).expect("major parses");
        assert_eq!(major, 12);
        let caps = cuda_family_constraints(major);
        assert!(
            caps.contains(&("cuda-bindings", ">=12,<13".to_string())),
            "caps: {caps:?}"
        );
        assert!(
            caps.contains(&("cuda-python", ">=12,<13".to_string())),
            "caps: {caps:?}"
        );
    }

    #[test]
    fn cuda_family_constraints_u32_max_fails_closed() {
        let major =
            cuda_major_from_specs(&[format!("=={}.0", u32::MAX)]).expect("maximum major parses");
        assert_eq!(major, u32::MAX);
        assert_eq!(
            cuda_family_constraints(major),
            vec![
                ("cuda-bindings", format!("=={}.*", u32::MAX)),
                ("cuda-python", format!("=={}.*", u32::MAX)),
            ]
        );
    }

    #[test]
    fn cuda_major_from_specs_handles_range_and_bare_forms() {
        assert_eq!(cuda_major_from_specs(&[">=12.8,<13".to_string()]), Some(12));
        assert_eq!(cuda_major_from_specs(&["12".to_string()]), Some(12));
        assert_eq!(cuda_major_from_specs(&["13.0".to_string()]), Some(13));
        assert_eq!(cuda_major_from_specs(&[]), None);
        assert_eq!(cuda_major_from_specs(&["*".to_string()]), None);
    }

    /// v4.2.0 (post mirror-solver deletion): the "prefer conda deps"
    /// guarantee, end to end at the unit level. A conda-pinned package
    /// (torch, name-mapped to conda's pytorch-gpu) must (a) participate
    /// in uv resolution as a constraint carrying conda provenance, and
    /// (b) be EXCLUDED from the emitted wheel closure so the conda
    /// package -- not a PyPI wheel -- provides it at install time.
    #[test]
    fn conda_pinned_torch_constrains_uv_and_is_excluded_from_closure() {
        // (a) conda pin -> uv constraint with provenance.
        let mut conda_deps = BTreeMap::new();
        conda_deps.insert("pytorch-gpu".into(), "==2.10.0".into());
        let name_map = mapped_name_map(&[("torch", "pytorch-gpu")]);
        let set = build_constraints(
            &conda_deps,
            &name_map,
            &Default::default(),
            "manifest",
            "default",
        );
        assert_eq!(set.constraints, vec!["torch==2.10.0".to_string()]);
        assert_eq!(set.provenance["torch"].conda_name, "pytorch-gpu");

        // (b) conda-routed name -> post-parse filter drops it from the
        // closure (wheels AND pins), the authoritative routing step.
        let pylock = r#"
lock-version = "1.0"
created-by = "uv"

[[packages]]
name = "torch"
version = "2.10.0"

[[packages.wheels]]
name = "torch-2.10.0-cp312-cp312-manylinux_2_28_x86_64.whl"
url = "https://files.pythonhosted.org/torch-2.10.0-cp312-cp312-manylinux_2_28_x86_64.whl"

[packages.wheels.hashes]
sha256 = "1111111111111111111111111111111111111111111111111111111111111111"

[[packages]]
name = "typing-extensions"
version = "4.12.0"

[[packages.wheels]]
name = "typing_extensions-4.12.0-py3-none-any.whl"
url = "https://files.pythonhosted.org/typing_extensions-4.12.0-py3-none-any.whl"

[packages.wheels.hashes]
sha256 = "3333333333333333333333333333333333333333333333333333333333333333"
"#;
        let mut exclude = BTreeSet::new();
        exclude.insert(canonical_conda_name("torch"));
        let closure =
            parse_pylock_closure(pylock, &target("3.12", "linux-64"), &exclude, "0.11.15").unwrap();
        let names: Vec<&str> = closure.wheels.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["typing-extensions"],
            "conda-routed torch must not ship as a PyPI wheel"
        );
        assert!(!closure.pins.contains_key("torch"));
    }

    // ---- pylock parsing ---------------------------------------------------

    const PYLOCK_FIXTURE: &str = r#"
lock-version = "1.0"
created-by = "uv"
requires-python = "==3.12.*"

[[packages]]
name = "numpy"
version = "2.1.0"

[[packages.wheels]]
name = "numpy-2.1.0-cp311-cp311-manylinux_2_17_x86_64.manylinux2014_x86_64.whl"
url = "https://files.pythonhosted.org/packages/aa/numpy-2.1.0-cp311-cp311-manylinux_2_17_x86_64.manylinux2014_x86_64.whl"
[packages.wheels.hashes]
sha256 = "1111111111111111111111111111111111111111111111111111111111111111"

[[packages.wheels]]
name = "numpy-2.1.0-cp312-cp312-manylinux_2_17_x86_64.manylinux2014_x86_64.whl"
url = "https://files.pythonhosted.org/packages/bb/numpy-2.1.0-cp312-cp312-manylinux_2_17_x86_64.manylinux2014_x86_64.whl"
[packages.wheels.hashes]
sha256 = "2222222222222222222222222222222222222222222222222222222222222222"

[[packages.wheels]]
name = "numpy-2.1.0-cp312-cp312-macosx_11_0_arm64.whl"
url = "https://files.pythonhosted.org/packages/cc/numpy-2.1.0-cp312-cp312-macosx_11_0_arm64.whl"
[packages.wheels.hashes]
sha256 = "3333333333333333333333333333333333333333333333333333333333333333"

[[packages]]
name = "typing-extensions"
version = "4.12.2"

[[packages.wheels]]
name = "typing_extensions-4.12.2-py3-none-any.whl"
url = "https://files.pythonhosted.org/packages/dd/typing_extensions-4.12.2-py3-none-any.whl"
[packages.wheels.hashes]
sha256 = "4444444444444444444444444444444444444444444444444444444444444444"

[[packages]]
name = "mujoco"
version = "3.5.0"

[[packages.wheels]]
name = "mujoco-3.5.0-cp312-cp312-manylinux_2_28_x86_64.whl"
url = "https://py.mujoco.org/mujoco-3.5.0-cp312-cp312-manylinux_2_28_x86_64.whl"
[packages.wheels.hashes]
sha256 = "5555555555555555555555555555555555555555555555555555555555555555"

[[packages]]
name = "isaaclab"
version = "2.0.0"
directory = { path = "wheels/isaaclab" }
"#;

    #[test]
    fn parse_pylock_selects_by_tag_and_filters() {
        let mut exclude = BTreeSet::new();
        exclude.insert("mujoco".to_string());
        let closure = parse_pylock_closure(
            PYLOCK_FIXTURE,
            &target("3.12", "linux-64"),
            &exclude,
            "0.11.15",
        )
        .unwrap();

        // mujoco excluded (conda-routed); isaaclab is a local source (pin
        // only); numpy + typing-extensions selected.
        let names: Vec<&str> = closure.wheels.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, vec!["numpy", "typing-extensions"]);

        let numpy = &closure.wheels[0];
        assert_eq!(numpy.version, "2.1.0");
        assert!(matches!(numpy.origin, Origin::Index));
        // cp312 linux wheel chosen over cp311 and macosx
        assert_eq!(
            numpy.filename,
            "numpy-2.1.0-cp312-cp312-manylinux_2_17_x86_64.manylinux2014_x86_64.whl"
        );
        assert_eq!(
            numpy.sha256.as_deref(),
            Some("2222222222222222222222222222222222222222222222222222222222222222")
        );
        assert!(numpy.url.as_deref().unwrap().starts_with("https://"));
        assert!(!numpy.must_ship);

        // pins include local-source packages and exclude the conda-routed one
        assert_eq!(
            closure.pins.get("isaaclab").map(String::as_str),
            Some("2.0.0")
        );
        assert_eq!(closure.pins.get("numpy").map(String::as_str), Some("2.1.0"));
        assert!(!closure.pins.contains_key("mujoco"));
        assert_eq!(closure.uv_version, "0.11.15");
    }

    /// A direct-URL wheel is recorded by `uv export` as a PEP 751
    /// `[packages.archive]`. Whether the archive carries a remote `url` (the
    /// pre-fix `name @ https://...` shape) OR a local `path` (the pre-fetched
    /// path-source shape), `parse_pylock_closure` classifies it as a local
    /// source: pin-only, NO index wheel. This equivalence is what makes the
    /// URL->path rewrite provenance-preserving for downstream consumers (the
    /// artifact + upstream URL are threaded through the materialize path, not
    /// the closure). Guards against a regression in the `is_local` predicate.
    #[test]
    fn parse_pylock_archive_url_and_path_are_both_pin_only() {
        let archive_url = r#"
[[packages]]
name = "isaacsim-extscache-kit"
version = "5.1.0"
[packages.archive]
url = "https://pypi.nvidia.com/x/isaacsim_extscache_kit-5.1.0-cp312-cp312-manylinux_2_34_x86_64.whl"
[packages.archive.hashes]
sha256 = "1111111111111111111111111111111111111111111111111111111111111111"
"#;
        let archive_path = r#"
[[packages]]
name = "isaacsim-extscache-kit"
version = "5.1.0"
[packages.archive]
path = "/store/deadbeef/isaacsim_extscache_kit-5.1.0-cp312-cp312-manylinux_2_34_x86_64.whl"
[packages.archive.hashes]
sha256 = "1111111111111111111111111111111111111111111111111111111111111111"
"#;
        for text in [archive_url, archive_path] {
            let closure =
                parse_pylock_closure(text, &target("3.12", "linux-64"), &BTreeSet::new(), "x")
                    .unwrap();
            // Pin recorded, but no index wheel emitted from the closure.
            assert_eq!(
                closure
                    .pins
                    .get("isaacsim-extscache-kit")
                    .map(String::as_str),
                Some("5.1.0"),
                "archive package must contribute a pin:\n{text}"
            );
            assert!(
                closure.wheels.is_empty(),
                "archive package must be pin-only (no index wheel):\n{text}"
            );
        }
    }

    #[test]
    fn parse_pylock_keeps_unhashed_index_wheel_for_backfill() {
        let text = r#"
[[packages]]
name = "foo"
version = "1.0"
[[packages.wheels]]
name = "foo-1.0-py3-none-any.whl"
url = "https://example.com/foo-1.0-py3-none-any.whl"
"#;
        let closure =
            parse_pylock_closure(text, &target("3.12", "linux-64"), &BTreeSet::new(), "x").unwrap();
        assert_eq!(closure.wheels.len(), 1);
        // Hash absent at parse; hash_unhashed_index_wheels() backfills it from
        // the fetched artifact bytes before the closure is used.
        assert_eq!(closure.wheels[0].sha256, None);
        assert_eq!(
            closure.wheels[0].url.as_deref(),
            Some("https://example.com/foo-1.0-py3-none-any.whl")
        );
    }

    #[test]
    fn parse_pylock_errors_on_sdist_only_package() {
        let text = r#"
[[packages]]
name = "gym"
version = "0.21.0"
[packages.sdist]
url = "https://files.pythonhosted.org/packages/ee/gym-0.21.0.tar.gz"
"#;
        let err = parse_pylock_closure(text, &target("3.12", "linux-64"), &BTreeSet::new(), "x")
            .unwrap_err();
        assert!(err.to_string().contains("retread-conda-deps"), "{err}");
    }

    #[test]
    fn parse_pylock_errors_when_no_compatible_wheel() {
        let text = r#"
[[packages]]
name = "foo"
version = "1.0"
[[packages.wheels]]
name = "foo-1.0-cp312-cp312-win_amd64.whl"
url = "https://example.com/foo-1.0-cp312-cp312-win_amd64.whl"
[packages.wheels.hashes]
sha256 = "6666666666666666666666666666666666666666666666666666666666666666"
"#;
        let err = parse_pylock_closure(text, &target("3.12", "linux-64"), &BTreeSet::new(), "x")
            .unwrap_err();
        assert!(err.to_string().contains("compatible"), "{err}");
    }

    // ---- conflict attribution --------------------------------------------

    #[test]
    fn attribute_conflict_names_conda_source() {
        let mut conda_deps = BTreeMap::new();
        conda_deps.insert("mujoco".to_string(), "==3.5.0".to_string());
        conda_deps.insert("numpy".to_string(), "==1.26.4".to_string());
        let set = build_constraints(
            &conda_deps,
            &BTreeMap::new(),
            &Default::default(),
            "manifest",
            "default",
        );

        let stderr = "  x No solution found when resolving dependencies:\n  \
             `-> Because dm-control depends on mujoco>=3.7 and you require mujoco==3.5.0,\n  \
                 we can conclude that your requirements are unsatisfiable.";
        let attributions = attribute_conflict(stderr, &set.provenance);
        assert_eq!(attributions.len(), 1, "{attributions:?}");
        let a = &attributions[0];
        assert_eq!(a.package, "mujoco");
        assert_eq!(a.required.as_deref(), Some(">=3.7"));
        assert_eq!(a.conflicting_constraint, "mujoco==3.5.0");
        assert_eq!(a.conda_source.conda_name, "mujoco");

        // And the rendered message carries the verbatim stderr + hint.
        let req = sample_request();
        let msg = format_lock_failure(&req, stderr, &attributions);
        assert!(msg.contains("No solution found"));
        assert!(msg.contains("retread solve"));
        assert!(msg.contains("conda package `mujoco`"));
    }

    /// F13(a). MEASURED (v13/v16 backend logs): `protomotions-deps-pack`
    /// locked `transformers==5.15.1`, whose `Requires-Dist` is
    /// `huggingface-hub>=1.5.0,<2.0`, into envs whose conda side had already
    /// solved `huggingface_hub 0.36.0` (a transitive of conda
    /// `transformers 4.57.6`, so NEVER a declared fact). The omission fired at
    /// emission time -- `conflict: ... required by wheel transformers==5.15.1;
    /// ==0.36.0 required by workspace conda fact` -- because the fact never
    /// reached `uv lock`. It must now be a constraint, so uv picks a
    /// transformers whose hub requirement admits 0.36.
    #[test]
    fn a_learned_transitive_conda_fact_reaches_uv_as_a_constraint() {
        let solved = BTreeMap::from([
            ("huggingface_hub".to_string(), "0.36.0".to_string()),
            ("transformers".to_string(), "4.57.6".to_string()),
            // Conda-only surface and unparseable versions are not uv pins.
            ("python".to_string(), "3.11.9".to_string()),
            ("libgcc-ng".to_string(), "13.2.0.h807b86a_5".to_string()),
        ]);
        // A DECLARED fact for transformers is already assembled; the learned
        // pass must not restate or overwrite operator intent.
        let mut declared = ConstraintSet::default();
        declared
            .constraints
            .push("transformers==4.57.6".to_string());
        declared.provenance.insert(
            "transformers".to_string(),
            ConstraintProvenance {
                constraint: "transformers==4.57.6".to_string(),
                conda_name: "transformers".to_string(),
                conda_version: "==4.57.6".to_string(),
                source: "workspace-solved".to_string(),
                env: "precise-consuming-envs".to_string(),
                provenance: Provenance::WorkspaceCondaFact("precise-consuming-envs".to_string()),
            },
        );

        let learned = learned_fact_constraints(
            &solved,
            &BTreeMap::new(),
            &Default::default(),
            &declared,
            &BTreeSet::new(),
            "precise-consuming-envs",
            "3.11",
        );

        assert_eq!(
            learned.constraints,
            vec!["huggingface-hub==0.36.0".to_string()],
            "the transitive conda fact -- and only it -- must reach uv",
        );
        let prov = &learned.provenance["huggingface-hub"];
        assert_eq!(prov.conda_name, "huggingface_hub");
        assert_eq!(prov.source, LEARNED_WORKSPACE_FACT_SOURCE);
        assert!(
            prov.source.contains("learned"),
            "a learned float must be distinguishable from declared intent: {}",
            prov.source,
        );
        assert_eq!(
            prov.provenance,
            Provenance::UvConstraint,
            "a learned float must not wear the provenance that arms Rule-3 routing",
        );
        assert_eq!(
            authority(&prov.provenance),
            Authority::Authoritative,
            "but it must still solve and attribute",
        );
    }

    /// F13(b). No workspace fact for a name means uv stays free to pick the
    /// newest release -- the learned pass must never invent a pin.
    #[test]
    fn a_name_absent_from_the_workspace_solve_gets_no_learned_pin() {
        let solved = BTreeMap::from([("numpy".to_string(), "2.1.0".to_string())]);
        let learned = learned_fact_constraints(
            &solved,
            &BTreeMap::new(),
            &Default::default(),
            &ConstraintSet::default(),
            &BTreeSet::new(),
            "precise-consuming-envs",
            "3.11",
        );
        assert!(
            !learned.provenance.contains_key("transformers")
                && !learned.provenance.contains_key("huggingface-hub"),
            "{:?}",
            learned.constraints,
        );
        // And an explicitly excluded name (override / keep-pypi / the pack's
        // own entry) is never pinned to the workspace float either.
        let excluded = learned_fact_constraints(
            &solved,
            &BTreeMap::new(),
            &Default::default(),
            &ConstraintSet::default(),
            &BTreeSet::from(["numpy".to_string()]),
            "precise-consuming-envs",
            "3.11",
        );
        assert!(excluded.constraints.is_empty(), "{excluded:?}");
    }

    /// F13(c). When the learned fact and the wheel requirement genuinely
    /// cannot both hold, the failure must be loud and name BOTH sides.
    #[test]
    fn an_unsatisfiable_learned_fact_names_both_sides() {
        let solved = BTreeMap::from([("huggingface_hub".to_string(), "0.36.0".to_string())]);
        let learned = learned_fact_constraints(
            &solved,
            &BTreeMap::new(),
            &Default::default(),
            &ConstraintSet::default(),
            &BTreeSet::new(),
            "precise-consuming-envs",
            "3.11",
        );

        let stderr = "  x No solution found when resolving dependencies:\n  \
             `-> Because transformers==5.15.1 depends on huggingface-hub>=1.5.0 and you \
                 require huggingface-hub==0.36.0, we can conclude that your requirements \
                 are unsatisfiable.";
        let attributions = attribute_conflict(stderr, &learned.provenance);
        assert_eq!(attributions.len(), 1, "{attributions:?}");
        assert_eq!(attributions[0].required.as_deref(), Some(">=1.5.0"));

        let msg = format_lock_failure(&sample_request(), stderr, &attributions);
        assert!(
            msg.contains("huggingface-hub>=1.5.0"),
            "the wheel side must be named: {msg}",
        );
        assert!(
            msg.contains("huggingface-hub==0.36.0")
                && msg.contains("conda package `huggingface_hub` ==0.36.0")
                && msg.contains(LEARNED_WORKSPACE_FACT_SOURCE),
            "the conda side, and that it is a learned float, must be named: {msg}",
        );
    }

    #[test]
    fn attribute_conflict_degrades_gracefully_on_unparseable_text() {
        let mut conda_deps = BTreeMap::new();
        conda_deps.insert("torch".to_string(), "==2.10.0".to_string());
        let set = build_constraints(
            &conda_deps,
            &BTreeMap::new(),
            &Default::default(),
            "manifest",
            "default",
        );
        // Name mentioned without a parseable range: record with required=None.
        let attributions = attribute_conflict("something about torch went wrong", &set.provenance);
        assert_eq!(attributions.len(), 1);
        assert_eq!(attributions[0].required, None);
        // Name not mentioned at all: no record.
        let none = attribute_conflict("unrelated failure", &set.provenance);
        assert!(none.is_empty());

        // Project-name boundary: `torch` must not attribute `torchvision`.
        let none = attribute_conflict(
            "isaacsim-core depends on torchvision==0.26.0",
            &set.provenance,
        );
        assert!(
            none.is_empty(),
            "torch prefix-matched torchvision: {none:?}"
        );
    }

    #[test]
    fn attribute_conflict_ignores_non_authoritative_provenance() {
        let make = |provenance| {
            BTreeMap::from([(
                "starlette".to_string(),
                ConstraintProvenance {
                    constraint: "starlette>=0.49.1".to_string(),
                    conda_name: "starlette".to_string(),
                    conda_version: ">=0.49.1".to_string(),
                    source: "typed test".to_string(),
                    env: "default".to_string(),
                    provenance,
                },
            )])
        };
        let stderr = "fastapi requires starlette<0.46 but starlette>=0.49.1 was requested";
        assert!(
            attribute_conflict(stderr, &make(Provenance::DepsFromRelaxed)).is_empty(),
            "an advisory deps-from floor must not authorize a workspace repair"
        );
        assert!(
            attribute_conflict(stderr, &make(Provenance::PriorSelection)).is_empty(),
            "a prior selection is only a preference"
        );
        assert_eq!(
            attribute_conflict(stderr, &make(Provenance::UvConstraint)).len(),
            1,
            "an authoritative uv constraint remains attributable"
        );
    }

    fn workspace_attribution(
        package: &str,
        required: Option<&str>,
        fact_version: &str,
        source: &str,
        provenance: Provenance,
    ) -> ConflictAttribution {
        ConflictAttribution {
            package: package.to_string(),
            required: required.map(str::to_string),
            conflicting_constraint: format!("{package}=={fact_version}"),
            conda_source: ConstraintProvenance {
                constraint: format!("{package}=={fact_version}"),
                conda_name: package.to_string(),
                conda_version: format!("=={fact_version}"),
                source: source.to_string(),
                env: "precise-consuming-envs".to_string(),
                provenance,
            },
        }
    }

    #[test]
    fn workspace_fact_exact_conflict_requests_graph_wide_override() {
        let mut req = sample_request();
        req.dependencies = vec!["isaacsim-core==6.0.0.1".to_string()];
        let attribution = workspace_attribution(
            "torch",
            Some("==2.11.0"),
            "2.10.0",
            "workspace-solved",
            Provenance::WorkspaceCondaFact("precise-consuming-envs".to_string()),
        );
        req.constraints = ConstraintSet {
            constraints: vec![attribution.conflicting_constraint.clone()],
            provenance: BTreeMap::from([("torch".to_string(), attribution.conda_source.clone())]),
            auto_route_constraint_indices: BTreeSet::new(),
        };
        let stderr = "  x No solution found when resolving dependencies:\n  \
             `-> Because isaacsim-core==6.0.0.1 depends on torch==2.11.0 and \
                 you require torch==2.10.0, your requirements are unsatisfiable.";
        let attributions = attribute_conflict(stderr, &req.constraints.provenance);
        let needed = workspace_fact_override_needed(&req, &attributions, "original uv error")
            .expect("a differing upstream exact pin must request a workspace-fact override");
        assert_eq!(
            needed.fact,
            WorkspaceFactOverride {
                pypi_name: "torch".to_string(),
                version: "2.10.0".to_string(),
            }
        );
        assert_eq!(needed.upstream_pin, "==2.11.0");
        assert_eq!(needed.original_error, "original uv error");
    }

    #[test]
    fn workspace_fact_override_classifier_abstains_without_proof_or_authority() {
        let mut req = sample_request();
        req.dependencies = vec!["isaacsim-core==6.0.0.1".to_string()];
        let classify = |req: &UvClosureRequest, attribution: ConflictAttribution| {
            workspace_fact_override_needed(req, &[attribution], "error")
        };

        for required in [
            Some("==2.10.0"), // identical
            Some("==2.10"),   // PEP 440-equivalent
            Some(">=2.11.0"), // range
            Some("==2.11.*"), // wildcard equality
            Some("===not-a-version"),
            None,
        ] {
            assert!(
                classify(
                    &req,
                    workspace_attribution(
                        "torch",
                        required,
                        "2.10.0",
                        "workspace-solved",
                        Provenance::WorkspaceCondaFact("precise-consuming-envs".to_string()),
                    )
                )
                .is_none(),
                "classifier must abstain for {required:?}"
            );
        }

        // PEP 440 equality without a local segment accepts a local fact on
        // the same public version, so this is not a contradiction.
        assert!(
            classify(
                &req,
                workspace_attribution(
                    "torch",
                    Some("==2.10.0"),
                    "2.10.0+cu129",
                    "workspace-solved",
                    Provenance::WorkspaceCondaFact("precise-consuming-envs".to_string()),
                )
            )
            .is_none()
        );
        for (source, provenance) in [
            ("manifest", Provenance::UvConstraint),
            ("cuda-major-table", Provenance::UvConstraint),
            ("auto-route", Provenance::PriorSelection),
        ] {
            assert!(
                classify(
                    &req,
                    workspace_attribution("torch", Some("==2.11.0"), "2.10.0", source, provenance,)
                )
                .is_none(),
                "non-Rule-1 source {source} must not authorize an override"
            );
        }
        assert!(
            classify(
                &req,
                workspace_attribution(
                    "torch",
                    Some("==2.11.0"),
                    "2.10.0",
                    "workspace-solved",
                    Provenance::UvConstraint,
                )
            )
            .is_none(),
            "a legacy source label must not substitute for typed workspace provenance"
        );

        let mut direct_root = req;
        direct_root.dependencies.push("torch==2.11.0".to_string());
        assert!(
            classify(
                &direct_root,
                workspace_attribution(
                    "torch",
                    Some("==2.11.0"),
                    "2.10.0",
                    "workspace-solved",
                    Provenance::WorkspaceCondaFact("precise-consuming-envs".to_string()),
                )
            )
            .is_none(),
            "an explicit direct root pin is user intent, not an upstream pin"
        );
    }

    // ---- Rule 1: one structured pre-lock workspace-owned plan -------------

    fn workspace_conda_provider(
        pypi_name: &str,
        conda_name: &str,
        version: &str,
        provenance: Provenance,
    ) -> WorkspaceCondaProvider {
        WorkspaceCondaProvider {
            pypi_name: PypiKey::from_pypi(pypi_name),
            conda_name: CondaName::new(conda_name),
            version: version.to_string(),
            provenance,
        }
    }

    #[tokio::test]
    async fn workspace_owned_impossible_transitive_pin_requests_drop() {
        let mut req = sample_request();
        req.dependencies = vec!["isaacsim-core==4.2.0.2".to_string()];
        let plan = plan_workspace_owned_prelock(
            &req,
            &BTreeSet::new(),
            vec![workspace_conda_provider(
                "opencv-python",
                "py-opencv",
                "4.11.0",
                Provenance::WorkspaceCondaFact("precise-consuming-envs".to_string()),
            )],
            &BTreeSet::new(),
            &|routes| async move {
                assert_eq!(routes[0].conda_name.as_spec(), "py-opencv");
                CoInstallVerdict::Sat
            },
        )
        .await;
        req.workspace_owned = plan;

        assert!(matches!(
            req.workspace_owned
                .providers
                .get(&PypiKey::from_pypi("opencv-python")),
            Some(WorkspaceOwnedProvider::WorkspaceConda { version, .. }) if version == "4.11.0"
        ));
        let project = synthesize_pyproject(&req);
        assert!(project.contains("\"opencv-python==4.11.0\""), "{project}");
        assert!(
            !project.contains(&format!("opencv-python ; {DROP_MARKER}")),
            "mapped conda ownership uses an exact provider, not a false marker"
        );
        assert!(effective_no_emit(&req).contains(&"opencv-python".to_string()));
    }

    #[tokio::test]
    async fn opencv_owned_drop_is_pre_lock() {
        let mut req = sample_request();
        req.dependencies = vec!["isaacsim-core==4.2.0.2".to_string()];
        req.workspace_owned = plan_workspace_owned_prelock(
            &req,
            &BTreeSet::new(),
            vec![workspace_conda_provider(
                "opencv-python",
                "py-opencv",
                "4.11.0",
                Provenance::WorkspaceCondaFact("precise-consuming-envs".to_string()),
            )],
            &BTreeSet::new(),
            &|_| async { CoInstallVerdict::Sat },
        )
        .await;
        let calls = Arc::new(Mutex::new(0usize));
        let solve = {
            let calls = Arc::clone(&calls);
            move |request: UvClosureRequest| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    *calls.lock().unwrap() += 1;
                    assert!(
                        effective_constraints(&request)
                            .constraints
                            .contains(&"opencv-python==4.11.0".to_string())
                    );
                    assert!(effective_no_emit(&request).contains(&"opencv-python".to_string()));
                    Ok(UvClosure {
                        wheels: vec![],
                        pins: BTreeMap::new(),
                        uv_version: "test".to_string(),
                        auto_routed: vec![],
                        auto_dropped: BTreeSet::from(["opencv-python".to_string()]),
                        effective_input_requirements: None,
                        dependency_graph: UvDependencyGraph::default(),
                    })
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let closure = auto_route_fixpoint_checked(
            &req,
            &AutoRouteOptions::default(),
            solve,
            |_name, _spec| Box::pin(async { None }),
            |_| Box::pin(async { CoInstallVerdict::Sat }),
        )
        .await
        .unwrap();
        assert_eq!(*calls.lock().unwrap(), 1);
        assert!(closure.auto_dropped.contains("opencv-python"));
    }

    #[tokio::test]
    async fn workspace_owned_drop_declines_for_first_party_direct_root() {
        let mut req = sample_request();
        req.dependencies = vec!["opencv-python==4.11.0".to_string()];
        let plan = plan_workspace_owned_prelock(
            &req,
            &BTreeSet::new(),
            vec![workspace_conda_provider(
                "opencv-python",
                "py-opencv",
                "4.11.0",
                Provenance::WorkspaceCondaFact("precise-consuming-envs".to_string()),
            )],
            &BTreeSet::new(),
            &|_| async { CoInstallVerdict::Sat },
        )
        .await;
        assert!(plan.providers.is_empty());
    }

    #[tokio::test]
    async fn workspace_owned_drop_declines_without_ownership_authority() {
        let mut req = sample_request();
        req.dependencies = vec!["isaacsim-core==4.2.0.2".to_string()];
        for provenance in [
            Provenance::UvConstraint,
            Provenance::PriorSelection,
            Provenance::DepsFromRelaxed,
        ] {
            let plan = plan_workspace_owned_prelock(
                &req,
                &BTreeSet::new(),
                vec![workspace_conda_provider(
                    "opencv-python",
                    "py-opencv",
                    "4.11.0",
                    provenance,
                )],
                &BTreeSet::new(),
                &|_| async {
                    panic!("non-authoritative candidates must not reach co-solve");
                    #[allow(unreachable_code)]
                    CoInstallVerdict::Sat
                },
            )
            .await;
            assert!(plan.providers.is_empty());
        }
    }

    /// The exact provider remains an additive uv constraint. Therefore uv,
    /// not an error-string classifier, decides whether a hidden upstream
    /// range accepts the workspace's selected conda version.
    #[tokio::test]
    async fn workspace_owned_drop_respects_upstream_satisfiability() {
        if detect_uv().await.is_err() {
            eprintln!("skipping: uv not found on PATH");
            return;
        }
        let tmp =
            std::env::temp_dir().join(format!("retread-workspace-provider-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let index = tmp.join("index");
        for (root, requirement) in [("goodroot", "torch>=2.0"), ("badroot", "torch>=2.11")] {
            let root_dir = index.join(root);
            let href = write_test_wheel(&root_dir, root, "1.0", &[requirement]);
            std::fs::write(
                root_dir.join("index.html"),
                format!("<a href=\"{href}\">{root}</a>"),
            )
            .unwrap();
        }
        let index_url = format!("file://{}/", index.display());
        let make_req = |root: &str| {
            let mut req = auto_route_req();
            req.dependencies = vec![format!("{root}==1.0")];
            req.index_urls = vec![index_url.clone()];
            req.workspace_owned.providers.insert(
                PypiKey::from_pypi("torch"),
                WorkspaceOwnedProvider::WorkspaceConda {
                    conda_name: CondaName::new("pytorch-gpu"),
                    version: "2.10.0".to_string(),
                    provenance: Provenance::WorkspaceCondaFact(
                        "precise-consuming-envs".to_string(),
                    ),
                },
            );
            req
        };

        let good = compute_closure(
            &make_req("goodroot"),
            &tmp.join("good-project"),
            &tmp.join("cache"),
            None,
            crate::config::SdistBuildPolicy::Never,
        )
        .await
        .unwrap();
        assert_eq!(good.auto_dropped, BTreeSet::from(["torch".to_string()]));
        assert!(!good.wheels.iter().any(|wheel| wheel.name == "torch"));

        let error = compute_closure(
            &make_req("badroot"),
            &tmp.join("bad-project"),
            &tmp.join("cache"),
            None,
            crate::config::SdistBuildPolicy::Never,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("uv lock failed"), "{error:#}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn workspace_owned_drop_retry_injects_unmatchable_override() {
        let mut req = sample_request();
        req.dependencies = vec!["isaacsim-core==4.2.0.2".to_string()];
        req.workspace_owned = plan_workspace_owned_prelock(
            &req,
            &BTreeSet::from([PypiKey::from_pypi("opencv-python")]),
            Vec::new(),
            &BTreeSet::new(),
            &|_| async {
                panic!("direct workspace PyPI ownership needs no conda solve");
                #[allow(unreachable_code)]
                CoInstallVerdict::Sat
            },
        )
        .await;
        let calls = Arc::new(Mutex::new(0usize));
        let raw = {
            let calls = Arc::clone(&calls);
            move |req: UvClosureRequest| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    *calls.lock().unwrap() += 1;
                    let project = synthesize_pyproject(&req);
                    assert!(project.contains(&format!("opencv-python ; {DROP_MARKER}")));
                    Ok(UvClosure {
                        wheels: vec![],
                        pins: BTreeMap::new(),
                        uv_version: "test".to_string(),
                        auto_routed: vec![],
                        auto_dropped: req.workspace_owned.dropped_without_uv(),
                        effective_input_requirements: None,
                        dependency_graph: UvDependencyGraph::default(),
                    })
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let learned = Arc::new(Mutex::new(Vec::new()));
        let mut solve = with_workspace_fact_overrides(raw, Arc::clone(&learned));
        let closure = solve(req).await.unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            1,
            "drop is present before first lock"
        );
        assert!(
            learned.lock().unwrap().is_empty(),
            "drop is not a heal fact"
        );
        assert_eq!(
            closure.auto_dropped,
            BTreeSet::from(["opencv-python".to_string()])
        );
    }

    // ---- auto-route (spec-uv-restructure M2) -------------------------------

    // ---- learned facts yield to the closure's hard requirements (F13 t2) ---

    /// Verbatim Pass-B prose measured on the cert relock of `sage-isaac-pack`
    /// (`tasks/retread-cold-solve/fix_f18_evdev_sdist/artifacts/passb.log:10-13`,
    /// ANSI stripped). Pass A had reported the HEALABLE `evdev` sdist error;
    /// this contradiction is what actually killed the lock.
    const SAGE_PASS_B_STDERR: &str = "\
  x No solution found when resolving dependencies:
  |-> Because torch==2.5.1+cu124 depends on sympy==1.13.1 and sympy==1.14.0,
      we can conclude that torch==2.5.1+cu124 cannot be used.
      And because torchvision==0.20.1+cu124 depends on torch, we can conclude
      that your project's requirements are unsatisfiable.";

    /// The learned `sympy==1.14.0` float F13 injects for that pack.
    fn sage_learned_sympy_constraints() -> ConstraintSet {
        learned_fact_constraints(
            &BTreeMap::from([("sympy".to_string(), "1.14.0".to_string())]),
            &BTreeMap::new(),
            &Default::default(),
            &ConstraintSet::default(),
            &BTreeSet::new(),
            "precise-consuming-envs",
            "3.11",
        )
    }

    #[test]
    fn a_learned_conda_fact_yields_to_a_hard_requirement_in_the_closure() {
        let learned = sage_learned_sympy_constraints();
        assert_eq!(learned.constraints, vec!["sympy==1.14.0".to_string()]);

        let attributions = attribute_conflict(SAGE_PASS_B_STDERR, &learned.provenance);
        let needed = learned_fact_yield_needed(&attributions, "pass A: evdev has no usable wheels")
            .expect(
                "a LEARNED float must yield to the pinned wheel's own Requires-Dist \
                 (8b5178b's ruling, applied at closure input)",
            );
        assert_eq!(needed.pypi_name, "sympy");
        assert_eq!(needed.learned_version, "1.14.0");
        let LearnedFactYieldReason::ContradictedBy {
            upstream_requirement,
        } = &needed.reason
        else {
            panic!(
                "a requirement-driven yield keeps its reason: {:?}",
                needed.reason
            );
        };
        assert!(
            upstream_requirement.contains("1.13.1"),
            "the yield must name the requirement it lost to: {upstream_requirement}",
        );
    }

    // ---- a learned fact whose PEP 440 TRANSLATION has no version (F13 t4) --

    /// Verbatim Pass-B prose from the 4.10.90 cert relock
    /// (`tasks/retread-cold-solve/certify_4_10_90/artifacts/cert3.backend.log`,
    /// ANSI stripped, 2026-08-19T19:37:26Z). conda's `tzdata 2026c` is a plain
    /// release in conda's calendar scheme; PEP 440 reads the `c` as an rc
    /// marker and normalizes it to `2026rc0`, which tzdata never published.
    const CERT3_TZDATA_PASS_B_STDERR: &str = "\
Using CPython 3.10.20 interpreter at: /users/glvov/.local/bin/python3.10
  \u{d7} No solution found when resolving dependencies for split (markers:
  \u{2502} python_full_version == '3.10.*' and platform_machine == 'x86_64' and
  \u{2502} sys_platform == 'linux'):
  \u{2570}\u{2500}\u{25b6} Because there is no version of tzdata==2026rc0 and pandas==2.3.3 depends
      on tzdata==2026rc0, we can conclude that pandas==2.3.3 cannot be used.
      And because open3d>=0.19.0 depends on pandas==2.3.3 and your project
      depends on open3d==0.19.0, we can conclude that your project's
      requirements are unsatisfiable.";

    /// The learned tzdata float F13 injected for `sage-isaac-pack`: the
    /// constraint LINE carries conda's spelling (`==2026c`), which uv
    /// normalizes to `==2026rc0` in its prose.
    fn cert3_learned_tzdata_constraints() -> ConstraintSet {
        let mut set = ConstraintSet::default();
        set.constraints.push("tzdata==2026c".to_string());
        set.provenance.insert(
            "tzdata".to_string(),
            ConstraintProvenance {
                constraint: "tzdata==2026c".to_string(),
                conda_name: "tzdata".to_string(),
                conda_version: "==2026c".to_string(),
                source: LEARNED_WORKSPACE_FACT_SOURCE.to_string(),
                env: "precise-consuming-envs".to_string(),
                provenance: Provenance::UvConstraint,
            },
        );
        set
    }

    #[tokio::test]
    async fn a_learned_fact_with_no_matching_pypi_version_yields_and_relocks() {
        let learned = cert3_learned_tzdata_constraints();
        let attributions = attribute_conflict(CERT3_TZDATA_PASS_B_STDERR, &learned.provenance);
        let needed = learned_fact_yield_needed(&attributions, CERT3_TZDATA_PASS_B_STDERR).expect(
            "`there is no version of tzdata==2026rc0` must yield the learned fact that \
             asked for it",
        );
        assert_eq!(needed.pypi_name, "tzdata");
        assert_eq!(
            needed.learned_version, "2026rc0",
            "the yield reports the PEP 440 translation uv actually saw",
        );
        assert_eq!(
            needed.reason,
            LearnedFactYieldReason::NoSuchVersion {
                conda_pin: "tzdata==2026c".to_string(),
            },
            "the WARN must be able to name BOTH spellings",
        );

        // ... and the wrapper must drop it and re-lock.
        let mut req = sample_request();
        req.constraints = cert3_learned_tzdata_constraints();
        let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let raw = {
            let seen = Arc::clone(&seen);
            move |req: UvClosureRequest| {
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    let lines = req.constraints.constraints.clone();
                    seen.lock().unwrap().push(lines.clone());
                    if lines.iter().any(|line| line == "tzdata==2026c") {
                        let attributions = attribute_conflict(
                            CERT3_TZDATA_PASS_B_STDERR,
                            &req.constraints.provenance,
                        );
                        let needed =
                            learned_fact_yield_needed(&attributions, CERT3_TZDATA_PASS_B_STDERR)
                                .expect("fixture must arm the yield");
                        return Err(anyhow::Error::new(needed));
                    }
                    Ok(UvClosure {
                        wheels: vec![],
                        pins: BTreeMap::from([("pandas".to_string(), "2.3.3".to_string())]),
                        uv_version: "test".to_string(),
                        auto_routed: vec![],
                        auto_dropped: BTreeSet::new(),
                        effective_input_requirements: None,
                        dependency_graph: UvDependencyGraph::default(),
                    })
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let yielded = Arc::new(Mutex::new(BTreeSet::new()));
        let mut solve = with_learned_fact_yields(raw, Arc::clone(&yielded));
        let closure = solve(req)
            .await
            .expect("dropping the unsatisfiable learned pin must let the closure resolve");
        assert_eq!(closure.pins["pandas"], "2.3.3");
        assert_eq!(
            *yielded.lock().unwrap(),
            BTreeSet::from(["tzdata".to_string()])
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "one retry, tzdata-free: {seen:?}");
        assert!(
            !seen[1].iter().any(|line| line.starts_with("tzdata")),
            "the retry carries no tzdata line: {:?}",
            seen[1],
        );
    }

    #[test]
    fn a_declared_fact_with_no_matching_pypi_version_never_yields() {
        let mut declared = ConstraintSet::default();
        declared.constraints.push("tzdata==2026c".to_string());
        declared.provenance.insert(
            "tzdata".to_string(),
            ConstraintProvenance {
                constraint: "tzdata==2026c".to_string(),
                conda_name: "tzdata".to_string(),
                conda_version: "==2026c".to_string(),
                source: "workspace conda fact".to_string(),
                env: "precise-consuming-envs".to_string(),
                provenance: Provenance::WorkspaceCondaFact("precise-consuming-envs".to_string()),
            },
        );
        let attributions = attribute_conflict(CERT3_TZDATA_PASS_B_STDERR, &declared.provenance);
        assert!(
            !attributions.is_empty(),
            "the declared pin is still attributed in the conflict prose",
        );
        assert!(
            learned_fact_yield_needed(&attributions, CERT3_TZDATA_PASS_B_STDERR).is_none(),
            "operator intent is never silently dropped: the error stays loud",
        );
    }

    /// F13 turn 5, cert4 backend log 20:04:08 (`unitree-rl-gym-pack`, target
    /// python 3.8): uv blames the learned `zipp==3.21.0` for a REQUIRES-PYTHON
    /// reason -- neither a version contradiction nor a missing version, so the
    /// two enumerated classes both miss it and the pack died. Verbatim, box
    /// drawing included.
    const CERT4_ZIPP_PASS_B_STDERR: &str = "\
Using CPython 3.8.20
  \u{d7} No solution found when resolving dependencies for split (markers:
  \u{2502} python_full_version == '3.8.*' and platform_machine == 'x86_64' and
  \u{2502} sys_platform == 'linux'):
  \u{2570}\u{2500}\u{25b6} Because the requested Python version (==3.8.*) does not satisfy
      Python>=3.9 and zipp==3.21.0 depends on Python>=3.9, we can conclude
      that zipp==3.21.0 cannot be used.
      And because etils[epath]>=0.2.0,<=1.3.0 depends on zipp==3.21.0 and the
      requested Python version (==3.8.*) does not satisfy Python>=3.9, we can
      conclude that etils[epath]<=0.2.0 cannot be used. (1)";

    /// The learned `zipp==3.21.0` float F13 injected for that pack, tagged
    /// exactly as `learned_fact_constraints` tags it.
    fn cert4_zipp_provenance(provenance: Provenance, source: &str) -> ConstraintSet {
        let mut set = ConstraintSet::default();
        set.constraints.push("zipp==3.21.0".to_string());
        set.provenance.insert(
            "zipp".to_string(),
            ConstraintProvenance {
                constraint: "zipp==3.21.0".to_string(),
                conda_name: "zipp".to_string(),
                conda_version: "==3.21.0".to_string(),
                source: source.to_string(),
                env: "precise-consuming-envs".to_string(),
                provenance,
            },
        );
        set
    }

    /// (a) ANY learned fact uv names in the conflict yields, whatever the
    /// reason class -- here `Requires-Python`, which no enumerated class
    /// matches -- and the warning carries uv's own sentence verbatim.
    #[tokio::test]
    async fn a_learned_fact_named_in_a_requires_python_conflict_yields_and_relocks() {
        let learned =
            cert4_zipp_provenance(Provenance::UvConstraint, LEARNED_WORKSPACE_FACT_SOURCE);
        let attributions = attribute_conflict(CERT4_ZIPP_PASS_B_STDERR, &learned.provenance);
        let needed = learned_fact_yield_needed(&attributions, CERT4_ZIPP_PASS_B_STDERR).expect(
            "a learned fact NAMED in the conflict must yield even when the reason is \
             requires-python",
        );
        assert_eq!(needed.pypi_name, "zipp");
        assert_eq!(needed.learned_version, "3.21.0");
        assert_eq!(needed.reason, LearnedFactYieldReason::NamedInConflict);
        assert_eq!(needed.reason.label(), "named-in-conflict");
        assert_eq!(
            needed.uv_reason,
            "Because the requested Python version (==3.8.*) does not satisfy Python>=3.9 \
             and zipp==3.21.0 depends on Python>=3.9, we can conclude that zipp==3.21.0 \
             cannot be used.",
            "the warning quotes uv's reason sentence for zipp verbatim",
        );

        // ... and the yield actually re-locks, zipp-free.
        let mut req = sample_request();
        req.constraints = learned;
        let seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let raw = {
            let seen = Arc::clone(&seen);
            move |req: UvClosureRequest| {
                seen.lock()
                    .unwrap()
                    .push(req.constraints.constraints.clone());
                let attempt = seen.lock().unwrap().len();
                Box::pin(async move {
                    if attempt == 1 {
                        let learned = cert4_zipp_provenance(
                            Provenance::UvConstraint,
                            LEARNED_WORKSPACE_FACT_SOURCE,
                        );
                        let attributions =
                            attribute_conflict(CERT4_ZIPP_PASS_B_STDERR, &learned.provenance);
                        return Err(anyhow::Error::new(
                            learned_fact_yield_needed(&attributions, CERT4_ZIPP_PASS_B_STDERR)
                                .expect("pass B blames the learned zipp fact"),
                        ));
                    }
                    Ok(UvClosure {
                        wheels: vec![],
                        pins: BTreeMap::from([("etils".to_string(), "0.9.0".to_string())]),
                        uv_version: "test".to_string(),
                        auto_routed: vec![],
                        auto_dropped: BTreeSet::new(),
                        effective_input_requirements: None,
                        dependency_graph: UvDependencyGraph::default(),
                    })
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let yielded = Arc::new(Mutex::new(BTreeSet::new()));
        let mut solve = with_learned_fact_yields(raw, Arc::clone(&yielded));
        let closure = solve(req)
            .await
            .expect("dropping the requires-python-incompatible learned pin must let it resolve");
        assert_eq!(closure.pins["etils"], "0.9.0");
        assert_eq!(
            *yielded.lock().unwrap(),
            BTreeSet::from(["zipp".to_string()])
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "one retry, zipp-free: {seen:?}");
        assert!(
            !seen[1].iter().any(|line| line.starts_with("zipp")),
            "the retry carries no zipp line: {:?}",
            seen[1],
        );
    }

    /// (b) The SAME prose against a DECLARED pin: operator intent never
    /// yields, so the error stays loud.
    #[test]
    fn a_declared_pin_named_in_a_requires_python_conflict_never_yields() {
        let declared = cert4_zipp_provenance(
            Provenance::WorkspaceCondaFact("precise-consuming-envs".to_string()),
            "workspace-solved",
        );
        let attributions = attribute_conflict(CERT4_ZIPP_PASS_B_STDERR, &declared.provenance);
        assert!(
            !attributions.is_empty(),
            "the declared pin is still attributed in the same prose",
        );
        assert!(
            learned_fact_yield_needed(&attributions, CERT4_ZIPP_PASS_B_STDERR).is_none(),
            "operator intent is never silently dropped: the error stays loud",
        );
    }

    /// (c) Injection side: the envs' own `python` record IS the provenance, so
    /// a fact learned under python 3.11 never reaches a python-3.8 bundle.
    #[test]
    fn learned_facts_from_another_python_minor_are_never_injected() {
        let solved = BTreeMap::from([
            ("python".to_string(), "3.11.14".to_string()),
            ("zipp".to_string(), "3.21.0".to_string()),
            ("numpy".to_string(), "2.4.6".to_string()),
        ]);
        assert!(
            learned_fact_constraints(
                &solved,
                &BTreeMap::new(),
                &Default::default(),
                &ConstraintSet::default(),
                &BTreeSet::new(),
                "precise-consuming-envs",
                "3.8",
            )
            .constraints
            .is_empty(),
            "facts selected by a python-3.11 solve are not facts about a 3.8 closure",
        );
        // Same python: every fact is injected exactly as before.
        assert_eq!(
            learned_fact_constraints(
                &solved,
                &BTreeMap::new(),
                &Default::default(),
                &ConstraintSet::default(),
                &BTreeSet::new(),
                "precise-consuming-envs",
                "3.11",
            )
            .constraints,
            vec!["numpy==2.4.6".to_string(), "zipp==3.21.0".to_string()],
        );
        // Provenance absent (no `python` record): inject, and let the
        // classifier be the safety net.
        let no_python = BTreeMap::from([("zipp".to_string(), "3.21.0".to_string())]);
        assert_eq!(
            learned_fact_constraints(
                &no_python,
                &BTreeMap::new(),
                &Default::default(),
                &ConstraintSet::default(),
                &BTreeSet::new(),
                "precise-consuming-envs",
                "3.8",
            )
            .constraints,
            vec!["zipp==3.21.0".to_string()],
        );
    }

    #[test]
    fn a_conda_only_version_spelling_is_never_injected_as_a_pypi_fact() {
        let learned = learned_fact_constraints(
            &BTreeMap::from([
                ("tzdata".to_string(), "2026c".to_string()),
                ("numpy".to_string(), "2.4.6".to_string()),
            ]),
            &BTreeMap::new(),
            &Default::default(),
            &ConstraintSet::default(),
            &BTreeSet::new(),
            "precise-consuming-envs",
            "3.11",
        );
        assert_eq!(
            learned.constraints,
            vec!["numpy==2.4.6".to_string()],
            "conda `2026c` translates to PEP 440 `2026rc0` (a version tzdata \
             never published), so it is not a fact about PyPI; a spelling that \
             survives normalization unchanged still is",
        );
        assert!(!learned.provenance.contains_key("tzdata"));
    }

    #[tokio::test]
    async fn a_yielded_learned_fact_is_dropped_and_the_closure_resolves() {
        let mut req = sample_request();
        req.constraints = sage_learned_sympy_constraints();

        let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let raw = {
            let seen = Arc::clone(&seen);
            move |req: UvClosureRequest| {
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    seen.lock()
                        .unwrap()
                        .push(req.constraints.constraints.clone());
                    if req
                        .constraints
                        .constraints
                        .iter()
                        .any(|line| line == "sympy==1.14.0")
                    {
                        let attributions =
                            attribute_conflict(SAGE_PASS_B_STDERR, &req.constraints.provenance);
                        let needed = learned_fact_yield_needed(
                            &attributions,
                            "pass A: evdev==1.7.1 has no usable wheels",
                        )
                        .expect("fixture must arm the yield");
                        return Err(anyhow::Error::new(needed));
                    }
                    Ok(UvClosure {
                        wheels: vec![],
                        pins: BTreeMap::from([("sympy".to_string(), "1.13.1".to_string())]),
                        uv_version: "test".to_string(),
                        auto_routed: vec![],
                        auto_dropped: BTreeSet::new(),
                        effective_input_requirements: None,
                        dependency_graph: UvDependencyGraph::default(),
                    })
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };

        let yielded = Arc::new(Mutex::new(BTreeSet::new()));
        let mut solve = with_learned_fact_yields(raw, Arc::clone(&yielded));
        let closure = solve(req)
            .await
            .expect("dropping the contradicting learned float must let the closure resolve");

        assert_eq!(closure.pins["sympy"], "1.13.1");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "exactly one retry: {seen:?}");
        assert!(
            !seen[1].iter().any(|line| line.starts_with("sympy")),
            "the retry's constraint set must carry no sympy pin at all: {:?}",
            seen[1],
        );
        assert_eq!(
            *yielded.lock().unwrap(),
            BTreeSet::from(["sympy".to_string()])
        );
    }

    /// The same `sympy==1.14.0` line, but produced by a co-activated sibling
    /// pack's RESOLVED pin (F30) instead of a learned conda fact.
    fn sibling_pin_sympy_constraints() -> ConstraintSet {
        let mut set = ConstraintSet::default();
        set.constraints.push("sympy==1.14.0".to_string());
        set.provenance.insert(
            "sympy".to_string(),
            ConstraintProvenance {
                constraint: "sympy==1.14.0".to_string(),
                conda_name: "sympy".to_string(),
                conda_version: "==1.14.0".to_string(),
                source: format!("{COACTIVATED_SIBLING_PIN_SOURCE_PREFIX}protomotions-deps-pack"),
                env: "precise-consuming-envs".to_string(),
                provenance: Provenance::UvConstraint,
            },
        );
        set
    }

    /// F30 guard (b): a sibling pin this closure genuinely cannot satisfy is
    /// ADVISORY -- it yields through the SAME machinery as a learned fact and
    /// the pack re-locks, instead of hard-failing on a co-resident's choice.
    /// The warning names the sibling bundle, not "learned conda fact".
    #[tokio::test]
    async fn an_incompatible_co_activated_sibling_pin_yields_and_relocks() {
        let sibling = sibling_pin_sympy_constraints();
        let attributions = attribute_conflict(SAGE_PASS_B_STDERR, &sibling.provenance);
        let needed = learned_fact_yield_needed(&attributions, "pass A: evdev has no usable wheels")
            .expect("a sibling's resolved pin must yield to a hard requirement in the closure");
        assert_eq!(needed.pypi_name, "sympy");
        assert_eq!(
            needed.source,
            format!("{COACTIVATED_SIBLING_PIN_SOURCE_PREFIX}protomotions-deps-pack"),
        );
        assert_eq!(
            advisory_source_label(&needed.source),
            "co-activated sibling pin from protomotions-deps-pack",
            "the yield warning must name the sibling that produced the pin",
        );

        let mut req = sample_request();
        req.constraints = sibling_pin_sympy_constraints();
        let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let raw = {
            let seen = Arc::clone(&seen);
            move |req: UvClosureRequest| {
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    seen.lock()
                        .unwrap()
                        .push(req.constraints.constraints.clone());
                    if req
                        .constraints
                        .constraints
                        .iter()
                        .any(|line| line == "sympy==1.14.0")
                    {
                        let attributions =
                            attribute_conflict(SAGE_PASS_B_STDERR, &req.constraints.provenance);
                        let needed = learned_fact_yield_needed(
                            &attributions,
                            "pass A: evdev==1.7.1 has no usable wheels",
                        )
                        .expect("fixture must arm the yield");
                        return Err(anyhow::Error::new(needed));
                    }
                    Ok(UvClosure {
                        wheels: vec![],
                        pins: BTreeMap::from([("sympy".to_string(), "1.13.1".to_string())]),
                        uv_version: "test".to_string(),
                        auto_routed: vec![],
                        auto_dropped: BTreeSet::new(),
                        effective_input_requirements: None,
                        dependency_graph: UvDependencyGraph::default(),
                    })
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let yielded = Arc::new(Mutex::new(BTreeSet::new()));
        let mut solve = with_learned_fact_yields(raw, Arc::clone(&yielded));
        let closure = solve(req)
            .await
            .expect("an incompatible sibling pin must yield, not fail the pack");
        assert_eq!(closure.pins["sympy"], "1.13.1");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "exactly one retry: {seen:?}");
        assert!(
            !seen[1].iter().any(|line| line.starts_with("sympy")),
            "the retry must carry no sibling sympy pin: {:?}",
            seen[1],
        );
        assert_eq!(
            *yielded.lock().unwrap(),
            BTreeSet::from(["sympy".to_string()]),
        );
    }

    /// A DECLARED workspace conda fact is still never yielded -- the sibling
    /// widening must not turn operator intent into an advisory float.
    #[test]
    fn a_declared_workspace_fact_still_never_yields_after_the_sibling_widening() {
        let mut declared = ConstraintSet::default();
        declared.constraints.push("sympy==1.14.0".to_string());
        declared.provenance.insert(
            "sympy".to_string(),
            ConstraintProvenance {
                constraint: "sympy==1.14.0".to_string(),
                conda_name: "sympy".to_string(),
                conda_version: "==1.14.0".to_string(),
                source: "workspace conda fact (declared)".to_string(),
                env: "consuming-envs".to_string(),
                provenance: Provenance::WorkspaceCondaFact("declared".to_string()),
            },
        );
        let attributions = attribute_conflict(SAGE_PASS_B_STDERR, &declared.provenance);
        assert!(
            learned_fact_yield_needed(&attributions, "pass A").is_none(),
            "declared operator intent keeps its own loud recovery",
        );
    }

    /// Verbatim Pass-B prose measured on the SECOND relock of `sage-isaac-pack`
    /// after `sympy` yielded
    /// (`tasks/retread-cold-solve/certify_4_10_90/artifacts/cert2.backend.log`,
    /// ANSI stripped, the 19:12:17 `uv closure pass B failed` record). Dropping
    /// the learned `sympy==1.14.0` uncovers the NEXT learned float in the same
    /// chain: `sympy==1.13.1`'s own `Requires-Dist: mpmath>=1.1.0,<1.4` excludes
    /// the learned `mpmath==1.4.1`.
    /// Job `5742776`, bundle `isaaclab-viral-pack`, python 3.11 / linux-64:
    /// uv's `-v` stderr, trimmed to the two regions that decide the
    /// attribution and otherwise verbatim.
    ///
    /// The TRACE half is uv exploring `tensorboard 2.21.0` and then
    /// backtracking off it -- the backtrack happens BECAUSE the learned
    /// `protobuf==5.29.3` constraint (which uv renders as the
    /// `protobuf>=5.29.3, <5.29.3+` transitive) is in force. The REPORT half
    /// is uv's conclusion, and it is about `datasets` / `fsspec[http]` /
    /// `xxhash` / `trl` / `isaacsim[all]`. **`protobuf` is not in it.**
    const P6R_VIRAL_GPU_STDERR: &str = "\
DEBUG Searching for a compatible version of tensorboard (*)
DEBUG Selecting: tensorboard==2.21.0 [compatible] (tensorboard-2.21.0-py3-none-any.whl)
DEBUG Adding transitive dependency for tensorboard==2.21.0: protobuf>=6.31.1, <8.0.0
DEBUG Adding transitive dependency for tensorboard==2.21.0: protobuf>=5.29.3, <5.29.3+
DEBUG Recording unit propagation conflict of protobuf from incompatibility of (tensorboard)
DEBUG Searching for a compatible version of tensorboard (<=2.20.0)
DEBUG Selecting: tensorboard==2.20.0 [compatible] (tensorboard-2.20.0-py3-none-any.whl)
DEBUG Adding transitive dependency for tensorboard==2.20.0: protobuf!=4.24.0, >=3.19.6
DEBUG Recording unit propagation conflict of datasets from incompatibility of (fsspec, trl)
DEBUG Package trl has too many conflicts (culprit), deprioritizing and backtracking
  \u{d7} No solution found when resolving dependencies for split (markers:
  \u{2502} python_full_version == '3.11.*' and platform_machine == 'x86_64' and
  \u{2502} sys_platform == 'linux'):
  \u{2570}\u{2500}\u{25b6} Because datasets>=3.0.2,<=3.2.0 depends on
      fsspec[http]>=2023.1.0,<=2024.9.0 and datasets>=3.0.0,<=3.0.1
      depends on fsspec[http]>=2023.1.0,<=2024.6.1, we can conclude that
      datasets>=3.0.0,<=3.2.0 depends on fsspec[http]>=2023.1.0,<=2024.9.0.
      (1)

      Because there is no version of xxhash==0.8.3 and datasets>=3.3.0 depends
      on xxhash==0.8.3, we can conclude that datasets>=3.3.0 cannot be used.
      And because we know from (1) that datasets>=3.0.0,<=3.2.0 depends on
      fsspec[http]>=2023.1.0,<=2024.9.0, we can conclude that datasets>=3.0.0
      depends on fsspec>=2023.1.0,<=2024.9.0.
      And because trl==0.17.0 depends on datasets>=3.0.0, we can conclude that
      trl==0.17.0 depends on fsspec>=2023.1.0,<=2024.9.0.
      And because isaacsim-core==5.1.0.0 depends on fsspec==2024.10.0 and
      isaacsim[all]==5.1.0.0 depends on isaacsim-core==5.1.0.0, we can
      conclude that isaacsim[all]==5.1.0.0 and trl==0.17.0 are incompatible.
      And because your project depends on isaacsim[all]==5.1.0 and
      trl==0.17.0, we can conclude that your project's requirements are
      unsatisfiable.";

    /// The two learned workspace conda facts that mattered in that run:
    /// `protobuf==5.29.3` (innocent -- uv honoured it) and `xxhash==0.8.3`
    /// (guilty -- conda's build spelling, which PyPI never published).
    fn p6r_viral_gpu_learned_constraints() -> ConstraintSet {
        learned_fact_constraints(
            &BTreeMap::from([
                ("protobuf".to_string(), "5.29.3".to_string()),
                ("xxhash".to_string(), "0.8.3".to_string()),
            ]),
            &BTreeMap::new(),
            &Default::default(),
            &ConstraintSet::default(),
            &BTreeSet::new(),
            "precise-consuming-envs",
            "3.11",
        )
    }

    /// p6r (a). A learned fact uv mentions ONLY while exploring -- and then
    /// backtracks past, because the fact itself forced the backtrack -- is
    /// not named in uv's conflict and must keep its constraint. The fact uv
    /// really did blame still yields, in the same call, so the guard cannot
    /// pass by making the yield path inert.
    #[test]
    fn p6r_a_learned_fact_named_only_in_uvs_resolver_trace_is_not_yielded() {
        let learned = p6r_viral_gpu_learned_constraints();
        let attributions = attribute_conflict(P6R_VIRAL_GPU_STDERR, &learned.provenance);
        let attributed: Vec<&str> = attributions
            .iter()
            .map(|a| a.package.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            attributed,
            vec!["xxhash"],
            "uv's REPORT blames xxhash and says nothing about protobuf; the \
             `protobuf>=6.31.1, <8.0.0` line lives in the resolver TRACE, on a \
             tensorboard candidate uv itself rejected because the learned \
             protobuf pin was in force (job 5742776)",
        );

        let needed = learned_fact_yield_needed(&attributions, P6R_VIRAL_GPU_STDERR)
            .expect("the fact uv DID blame must still yield -- this fix narrows the text \
                     attribution reads, it does not disarm the yield");
        assert_eq!(needed.pypi_name, "xxhash");
        assert_eq!(needed.learned_version, "0.8.3");
    }

    /// p6aa guard, boarded p6z-2 (= p6w-3). A TRACE AFTER THE MARKER IS STILL
    /// A TRACE.
    ///
    /// Both halves of this fixture are already in the tree and both are
    /// measured: [`P6R_VIRAL_GPU_STDERR`] is job 5742776's uv `-v` stderr,
    /// whose trace explores `tensorboard 2.21.0` (and so names `protobuf`)
    /// before uv backtracks off it and concludes about `datasets` /
    /// `fsspec[http]` / `xxhash`; the second half is the shape arm 5772100
    /// actually handed up, a Pass A report joined to Pass B's raw DEBUG log by
    /// [`PASS_B_BANNER`].
    ///
    /// RED on `f59aa35`: `uv_conflict_report`'s marker branch returned
    /// everything from the `\u{d7}` line to the END of the text, so the slice
    /// ran straight into Pass B. `attribute_conflict` then read a `protobuf`
    /// requirement out of Pass B's trace and attributed it -- and
    /// `learned_fact_yield_needed` would have dropped the learned
    /// `protobuf==5.29.3` pin that was doing its job, which is precisely the
    /// defect p6r fixed for the single-pass case and never fixed for this one.
    ///
    /// p6w fixed it for `attribute_auto_imports_failure` by stripping the
    /// trace a second time in that function. This guard is about the OTHER
    /// caller, which had no such repair.
    #[test]
    fn p6aa_b_a_trace_after_uvs_conclusion_is_stripped_for_attribute_conflict_too() {
        let two_passes = format!(
            "{P6R_VIRAL_GPU_STDERR}\n\n{PASS_B_BANNER}\n\n{}",
            "\
uv lock failed for bundle `isaaclab-viral-pack` (python 3.11, linux-64):
DEBUG Searching for a compatible version of tensorboard (*)
DEBUG Selecting: tensorboard==2.21.0 [compatible]
DEBUG Adding transitive dependency for tensorboard==2.21.0: protobuf>=6.31.1, <8.0.0
DEBUG Recording unit propagation conflict of protobuf from incompatibility of (tensorboard)
",
        );

        // NON-VACUITY, stated before the claim: the trace really does name
        // `protobuf` after uv's marker, so a guard that passes does so because
        // the trace is excluded and not because the name is absent.
        let marker = two_passes
            .find('\u{d7}')
            .expect("the fixture carries uv's conclusion marker");
        assert!(
            two_passes[marker..].contains("protobuf"),
            "the fixture must name protobuf AFTER the marker or this guard is vacuous",
        );

        let learned = p6r_viral_gpu_learned_constraints();
        let attributions = attribute_conflict(&two_passes, &learned.provenance);
        let attributed: Vec<&str> = attributions.iter().map(|a| a.package.as_str()).collect();
        assert_eq!(
            attributed,
            vec!["xxhash"],
            "uv's CONCLUSION blames xxhash; the protobuf line lives in a resolver \
             TRACE that happens to sit AFTER the marker, and the marker anchors \
             where the report STARTS, not where it ends",
        );

        // And the yield decision that reads this text agrees: the innocent
        // learned pin keeps its constraint.
        let needed = learned_fact_yield_needed(
            &attribute_conflict(&two_passes, &learned.provenance),
            &two_passes,
        )
        .expect("the fact uv DID blame must still yield");
        assert_eq!(
            needed.pypi_name, "xxhash",
            "a two-pass text must not turn an innocent pin into the culprit",
        );

        // The single-pass text is UNCHANGED and still borrowed byte for byte:
        // this is a widening of an existing rule, not a new normalisation.
        let (_prelude, single) = uv_conflict_report(P6W_SINGLE_PASS_REPORT_NO_TRACE);
        assert!(
            matches!(single, std::borrow::Cow::Borrowed(_)),
            "a report with no trace after the marker must not be rebuilt",
        );
        assert_eq!(
            AsRef::<str>::as_ref(&single),
            P6W_SINGLE_PASS_REPORT_NO_TRACE.trim_start_matches("Using CPython 3.12.14\n"),
            "and its bytes must be uv's own, indentation included",
        );
    }

    /// A plain single-pass failure: interpreter banner, marker, conclusion, no
    /// trace anywhere after the marker. The control for the guard above.
    const P6W_SINGLE_PASS_REPORT_NO_TRACE: &str = "\
Using CPython 3.12.14
  \u{d7} No solution found when resolving dependencies:
  \u{2570}\u{2500}\u{25b6} Because unitree-sdk2py was not found in the package registry and your
      project depends on unitree-sdk2py, we can conclude that your project's
      requirements are unsatisfiable.";

    /// p6r (b), the outcome the arm reads: with the innocent pin kept, the
    /// closure's own resolution takes the tensorboard whose `Requires-Dist`
    /// ADMITS conda's `protobuf 5.29.3`, so the conda `constrains` row the
    /// bundle goes on to emit agrees with the workspace instead of demanding
    /// `>=6.31.1`.
    ///
    /// The stub resolver is uv in miniature over the two candidate wheels the
    /// run actually saw: `tensorboard 2.21.0` (`protobuf>=6.31.1,<8`) and
    /// `2.20.0` (`protobuf!=4.24.0,>=3.19.6`), highest-compatible-first
    /// against whatever protobuf constraint the request carries. It fails
    /// with the captured stderr for as long as the request still holds the
    /// genuinely unsatisfiable `xxhash==0.8.3`, which is what made the run
    /// re-lock over and over.
    #[tokio::test]
    async fn p6r_the_closure_keeps_the_learned_pin_and_picks_the_tensorboard_that_admits_it() {
        let mut req = sample_request();
        req.constraints = p6r_viral_gpu_learned_constraints();

        let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let raw = {
            let seen = Arc::clone(&seen);
            move |req: UvClosureRequest| {
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    seen.lock()
                        .unwrap()
                        .push(req.constraints.constraints.clone());
                    if req
                        .constraints
                        .constraints
                        .iter()
                        .any(|line| line == "xxhash==0.8.3")
                    {
                        let attributions =
                            attribute_conflict(P6R_VIRAL_GPU_STDERR, &req.constraints.provenance);
                        return Err(
                            match learned_fact_yield_needed(&attributions, P6R_VIRAL_GPU_STDERR) {
                                Some(needed) => anyhow::Error::new(needed),
                                None => anyhow!("no solution found"),
                            },
                        );
                    }
                    // uv in miniature: highest tensorboard whose own
                    // `Requires-Dist` on protobuf agrees with the constraint.
                    let protobuf_pin = req
                        .constraints
                        .constraints
                        .iter()
                        .find_map(|line| line.strip_prefix("protobuf=="))
                        .map(|v| {
                            uv_pep508::uv_pep440::Version::from_str(v)
                                .expect("fixture pins a PEP 440 version")
                        });
                    let (tensorboard, requires_protobuf) = [
                        ("2.21.0", ">=6.31.1,<8"),
                        ("2.20.0", "!=4.24.0,>=3.19.6"),
                    ]
                    .into_iter()
                    .find(|(_, requires)| {
                        let specs =
                            uv_pep508::uv_pep440::VersionSpecifiers::from_str(requires)
                                .expect("fixture specifiers parse");
                        protobuf_pin
                            .as_ref()
                            .is_none_or(|pin| specs.contains(pin))
                    })
                    .expect("one of the two candidates always resolves");
                    Ok(UvClosure {
                        wheels: vec![],
                        pins: BTreeMap::from([
                            ("tensorboard".to_string(), tensorboard.to_string()),
                            ("requires-protobuf".to_string(), requires_protobuf.to_string()),
                        ]),
                        uv_version: "test".to_string(),
                        auto_routed: vec![],
                        auto_dropped: BTreeSet::new(),
                        effective_input_requirements: None,
                        dependency_graph: UvDependencyGraph::default(),
                    })
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };

        let yielded = Arc::new(Mutex::new(BTreeSet::new()));
        let mut solve = with_learned_fact_yields(raw, Arc::clone(&yielded));
        let closure = solve(req)
            .await
            .expect("dropping the guilty xxhash fact must let the closure resolve");

        assert_eq!(
            closure.pins["tensorboard"], "2.20.0",
            "with `protobuf==5.29.3` still constraining the closure, 2.21.0's \
             `protobuf>=6.31.1,<8` is out of reach and 2.20.0 is the pick",
        );
        let emitted = uv_pep508::uv_pep440::VersionSpecifiers::from_str(
            &closure.pins["requires-protobuf"],
        )
        .expect("the emitted constrains bound parses");
        assert!(
            emitted.contains(
                &uv_pep508::uv_pep440::Version::from_str("5.29.3").expect("5.29.3 parses")
            ),
            "the conda `constrains` row this bundle emits must admit the \
             workspace's own conda protobuf 5.29.3; got `{emitted}`",
        );
        assert_eq!(
            *yielded.lock().unwrap(),
            BTreeSet::from(["xxhash".to_string()]),
            "only the fact uv's report blamed may be given up; job 5742776 gave \
             up ~130 of them, protobuf among the first, on trace mentions alone",
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "one retry, not one per learned fact",
        );
    }

    const SAGE_PASS_B_STDERR_ROUND_2: &str = "\
  x No solution found when resolving dependencies:
  |-> Because sympy==1.13.1 depends on mpmath>=1.1.0,<1.4 and mpmath==1.4.1,
      we can conclude that sympy==1.13.1 cannot be used.
      And because torch==2.5.1+cu124 depends on sympy==1.13.1, we can conclude
      that torch==2.5.1+cu124 cannot be used.";

    /// Both learned floats F13 injects for that pack, in one set.
    fn sage_learned_sympy_and_mpmath_constraints() -> ConstraintSet {
        learned_fact_constraints(
            &BTreeMap::from([
                ("sympy".to_string(), "1.14.0".to_string()),
                ("mpmath".to_string(), "1.4.1".to_string()),
            ]),
            &BTreeMap::new(),
            &Default::default(),
            &ConstraintSet::default(),
            &BTreeSet::new(),
            "precise-consuming-envs",
            "3.11",
        )
    }

    /// F13 turn 3. A RANGE requirement (`mpmath>=1.1.0,<1.4`) must be read
    /// whole. `attribute_conflict`'s specifier capture stopped at the first
    /// comma, so the range arrived as `>=1.1.0` -- which ACCEPTS the learned
    /// `1.4.1`, so the yield never fired and the second round died as a plain
    /// Pass-B failure (cert2 backend log, 19:12:17).
    #[test]
    fn a_range_requirement_is_attributed_whole_not_truncated_at_the_comma() {
        let learned = sage_learned_sympy_and_mpmath_constraints();
        let attributions = attribute_conflict(SAGE_PASS_B_STDERR_ROUND_2, &learned.provenance);
        let mpmath = attributions
            .iter()
            .find(|a| a.package == "mpmath")
            .expect("mpmath is named in the conflict");
        assert_eq!(
            mpmath.required.as_deref(),
            Some(">=1.1.0,<1.4"),
            "the whole specifier SET is the requirement; truncating at the comma \
             turns an exclusion into an acceptance: {mpmath:?}",
        );
    }

    /// F13 turn 3. The yield must ITERATE: `sage-isaac-pack` has a CHAIN of
    /// learned floats (sympy, then mpmath) and yielding only the first left the
    /// second to kill the lock.
    #[tokio::test]
    async fn learned_facts_yield_in_sequence_until_the_closure_resolves() {
        let mut req = sample_request();
        req.constraints = sage_learned_sympy_and_mpmath_constraints();

        let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let raw = {
            let seen = Arc::clone(&seen);
            move |req: UvClosureRequest| {
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    let lines = req.constraints.constraints.clone();
                    seen.lock().unwrap().push(lines.clone());
                    // Round 1: sympy's learned float contradicts torch's pin.
                    // Round 2: with sympy gone, uv reaches sympy==1.13.1 and
                    // its mpmath range contradicts mpmath's learned float.
                    let stderr = if lines.iter().any(|line| line == "sympy==1.14.0") {
                        Some(SAGE_PASS_B_STDERR)
                    } else if lines.iter().any(|line| line == "mpmath==1.4.1") {
                        Some(SAGE_PASS_B_STDERR_ROUND_2)
                    } else {
                        None
                    };
                    if let Some(stderr) = stderr {
                        let attributions = attribute_conflict(stderr, &req.constraints.provenance);
                        let needed = learned_fact_yield_needed(&attributions, "pass A: evdev")
                            .expect("fixture must arm the yield");
                        return Err(anyhow::Error::new(needed));
                    }
                    Ok(UvClosure {
                        wheels: vec![],
                        pins: BTreeMap::from([
                            ("sympy".to_string(), "1.13.1".to_string()),
                            ("mpmath".to_string(), "1.3.0".to_string()),
                        ]),
                        uv_version: "test".to_string(),
                        auto_routed: vec![],
                        auto_dropped: BTreeSet::new(),
                        effective_input_requirements: None,
                        dependency_graph: UvDependencyGraph::default(),
                    })
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };

        let yielded = Arc::new(Mutex::new(BTreeSet::new()));
        let mut solve = with_learned_fact_yields(raw, Arc::clone(&yielded));
        let closure = solve(req)
            .await
            .expect("a CHAIN of contradicting learned floats must all yield");

        assert_eq!(closure.pins["mpmath"], "1.3.0");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3, "two retries, one per yielded fact: {seen:?}");
        assert!(
            !seen[2]
                .iter()
                .any(|line| line.starts_with("sympy") || line.starts_with("mpmath")),
            "the final constraint set carries neither yielded float: {:?}",
            seen[2],
        );
        // One WARN line per insert (uv_closure.rs, the `warn!` immediately
        // after the `inserted` check), so two yields == two WARN lines.
        assert_eq!(
            *yielded.lock().unwrap(),
            BTreeSet::from(["sympy".to_string(), "mpmath".to_string()]),
        );
    }

    /// F13 turn 5 SUPERSEDES this test's original assertion. It used to require
    /// that a learned fact whose named requirement ACCEPTS it stays injected.
    /// Learned facts are advisory, and cert4 showed uv blames them for reasons
    /// that have nothing to do with the requirement it echoes (requires-python,
    /// markers), so being NAMED in the conflict is now the whole trigger and
    /// the accepting-requirement case yields under `named-in-conflict`.
    #[test]
    fn a_learned_fact_an_accepting_requirement_names_still_yields() {
        let learned = sage_learned_sympy_constraints();
        // Same shape, but the closure's requirement ACCEPTS the learned float.
        let compatible = "Because torch==2.5.1+cu124 depends on sympy>=1.13 and sympy==1.14.0, \
                          we can conclude that torch==2.5.1+cu124 cannot be used.";
        let attributions = attribute_conflict(compatible, &learned.provenance);
        let needed = learned_fact_yield_needed(&attributions, compatible)
            .expect("a learned fact uv names in the conflict yields whatever the reason");
        assert_eq!(needed.pypi_name, "sympy");
        assert_eq!(needed.reason, LearnedFactYieldReason::NamedInConflict);
        assert_eq!(
            needed.uv_reason,
            compatible.split_whitespace().collect::<Vec<_>>().join(" ")
        );

        // A DECLARED fact is operator intent and never yields: it keeps its own
        // (opposite-direction) Rule-3 recovery.
        let mut declared = ConstraintSet::default();
        declared.constraints.push("sympy==1.14.0".to_string());
        declared.provenance.insert(
            "sympy".to_string(),
            ConstraintProvenance {
                constraint: "sympy==1.14.0".to_string(),
                conda_name: "sympy".to_string(),
                conda_version: "==1.14.0".to_string(),
                source: "workspace-solved".to_string(),
                env: "precise-consuming-envs".to_string(),
                provenance: Provenance::WorkspaceCondaFact("precise-consuming-envs".to_string()),
            },
        );
        let attributions = attribute_conflict(SAGE_PASS_B_STDERR, &declared.provenance);
        assert!(
            !attributions.is_empty(),
            "the declared fact is still attributed to the conflict",
        );
        assert!(
            learned_fact_yield_needed(&attributions, "original").is_none(),
            "a DECLARED workspace fact stays hard",
        );
    }

    #[test]
    fn a_pass_b_failure_names_both_passes() {
        let pass_a = "uv lock failed for bundle `sage-isaac-pack`:\n\
                      Because evdev==1.7.1 has no usable wheels and building from \
                      source is disabled";
        let message = both_passes_failed(pass_a, SAGE_PASS_B_STDERR);
        assert!(
            message.contains("evdev==1.7.1"),
            "pass A's text must survive: {message}",
        );
        assert!(
            message.contains("sympy==1.13.1") && message.contains("torch==2.5.1+cu124"),
            "pass B's text is what actually killed the lock and must be reported: {message}",
        );
        assert!(
            message.contains("pass B"),
            "the message must say which pass each half came from: {message}",
        );
    }

    fn workspace_fact_needed_error(name: &str, version: &str, upstream_pin: &str) -> anyhow::Error {
        anyhow::Error::new(WorkspaceFactOverrideNeeded {
            fact: WorkspaceFactOverride {
                pypi_name: name.to_string(),
                version: version.to_string(),
            },
            upstream_pin: upstream_pin.to_string(),
            original_error: format!("{name} exact-pin conflict"),
        })
    }

    #[tokio::test]
    async fn workspace_fact_override_retry_accumulates_torch_family() {
        let calls = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let projects = Arc::new(Mutex::new(Vec::<String>::new()));
        let solve = {
            let calls = Arc::clone(&calls);
            let projects = Arc::clone(&projects);
            move |req: UvClosureRequest| {
                let calls = Arc::clone(&calls);
                let projects = Arc::clone(&projects);
                Box::pin(async move {
                    calls.lock().unwrap().push(req.overrides.clone());
                    for (name, fact, upstream) in [
                        ("torch", "2.10.0", "==2.11.0"),
                        ("torchvision", "0.25.0", "==0.26.0"),
                        ("torchaudio", "2.10.0", "==2.11.0"),
                    ] {
                        let line = format!("{name}=={fact}");
                        if !req.overrides.iter().any(|candidate| candidate == &line) {
                            return Err(workspace_fact_needed_error(name, fact, upstream));
                        }
                    }
                    projects.lock().unwrap().push(synthesize_pyproject(&req));
                    Ok(UvClosure {
                        wheels: vec![],
                        pins: BTreeMap::from([
                            ("torch".to_string(), "2.10.0".to_string()),
                            ("torchvision".to_string(), "0.25.0".to_string()),
                            ("torchaudio".to_string(), "2.10.0".to_string()),
                        ]),
                        uv_version: "test".to_string(),
                        auto_routed: vec![],
                        auto_dropped: BTreeSet::new(),
                        effective_input_requirements: None,
                        dependency_graph: UvDependencyGraph::default(),
                    })
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let learned = Arc::new(Mutex::new(Vec::new()));
        let mut solve = with_workspace_fact_overrides(solve, Arc::clone(&learned));
        let mut req = sample_request();
        req.dependencies = vec!["isaacsim-core==6.0.0.1".to_string()];

        let closure = solve(req.clone()).await.unwrap();
        assert_eq!(closure.pins["torch"], "2.10.0");
        assert_eq!(closure.pins["torchvision"], "0.25.0");
        assert_eq!(closure.pins["torchaudio"], "2.10.0");
        let effective_inputs = closure.effective_input_requirements.as_ref().unwrap();
        assert!(
            effective_inputs["torch"].iter().any(|input| {
                input.specifiers == "==2.10.0"
                    && input.source == "uv override requirement `torch==2.10.0`"
                    && input.provenance == Provenance::UvOverride
                    && input.role == AutoRouteInputRole::Override
            }),
            "the closure must retain the learned override from the actual successful request"
        );
        assert!(
            effective_inputs["torch"]
                .iter()
                .all(|input| input.role != AutoRouteInputRole::Requirement),
            "the learned override must replace ordinary requirements while retaining constraints"
        );

        let trio = |lines: &[String]| -> BTreeSet<String> {
            lines
                .iter()
                .filter(|line| {
                    matches!(
                        override_name(line).as_deref(),
                        Some("torch" | "torchvision" | "torchaudio")
                    )
                })
                .cloned()
                .collect()
        };
        let calls_after_first = calls.lock().unwrap().clone();
        assert_eq!(calls_after_first.len(), 4);
        assert_eq!(trio(&calls_after_first[0]), BTreeSet::new());
        assert_eq!(
            trio(&calls_after_first[1]),
            BTreeSet::from(["torch==2.10.0".to_string()])
        );
        assert_eq!(
            trio(&calls_after_first[2]),
            BTreeSet::from([
                "torch==2.10.0".to_string(),
                "torchvision==0.25.0".to_string(),
            ])
        );
        let all_three = BTreeSet::from([
            "torch==2.10.0".to_string(),
            "torchvision==0.25.0".to_string(),
            "torchaudio==2.10.0".to_string(),
        ]);
        assert_eq!(trio(&calls_after_first[3]), all_three);

        let project = projects.lock().unwrap()[0].clone();
        let parsed: toml::Value = toml::from_str(&project).unwrap();
        let rendered = parsed["tool"]["uv"]["override-dependencies"]
            .as_array()
            .unwrap();
        for line in ["torch==2.10.0", "torchvision==0.25.0", "torchaudio==2.10.0"] {
            assert_eq!(
                rendered
                    .iter()
                    .filter(|value| value.as_str() == Some(line))
                    .count(),
                1,
                "{line} must be emitted exactly once under override-dependencies"
            );
        }

        // A later auto-route/sdist outer relock starts from a fresh base
        // request; the shared ledger must seed all facts before its first raw
        // solve, with no rediscovery calls.
        solve(req).await.unwrap();
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 5);
        assert_eq!(trio(&calls[4]), all_three);
        assert_eq!(learned.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn workspace_fact_override_retry_respects_existing_override() {
        for existing in ["torch>=2.9".to_string(), format!("torch ; {DROP_MARKER}")] {
            let calls = Arc::new(Mutex::new(0usize));
            let raw = {
                let calls = Arc::clone(&calls);
                move |_req: UvClosureRequest| {
                    *calls.lock().unwrap() += 1;
                    Box::pin(async {
                        Err(workspace_fact_needed_error("torch", "2.10.0", "==2.11.0"))
                    }) as futures::future::BoxFuture<'static, Result<UvClosure>>
                }
            };
            let learned = Arc::new(Mutex::new(Vec::new()));
            let mut solve = with_workspace_fact_overrides(raw, Arc::clone(&learned));
            let mut req = sample_request();
            req.overrides.push(existing);
            let error = solve(req).await.unwrap_err().to_string();
            assert!(error.contains("torch exact-pin conflict"), "{error}");
            assert_eq!(*calls.lock().unwrap(), 1, "must not retry over user intent");
            assert!(learned.lock().unwrap().is_empty());
        }
    }

    /// Canned repodata: conda name -> hit. Mirrors how a real channel
    /// would answer `find_route(name, ==version)`.
    fn canned_probe(
        hits: BTreeMap<String, RouteProbeHit>,
    ) -> impl Fn(String, String) -> futures::future::BoxFuture<'static, Option<RouteProbeHit>> {
        move |name: String, _spec: String| {
            let hit = hits.get(&name).cloned();
            Box::pin(async move { hit })
        }
    }

    /// Canned solve: parse the shared pylock fixture with the request's
    /// CURRENT `no_emit_packages` as the exclude set (exactly what the
    /// real compute_closure does post-export), recording each request.
    fn canned_solve(
        calls: Arc<Mutex<Vec<UvClosureRequest>>>,
    ) -> impl FnMut(UvClosureRequest) -> futures::future::BoxFuture<'static, Result<UvClosure>>
    {
        move |r: UvClosureRequest| {
            let calls = Arc::clone(&calls);
            Box::pin(async move {
                calls.lock().unwrap().push(r.clone());
                let exclude: BTreeSet<String> = r
                    .no_emit_packages
                    .iter()
                    .map(|n| canonical_conda_name(n))
                    .collect();
                parse_pylock_closure(
                    PYLOCK_FIXTURE,
                    &WheelTarget {
                        python_version: "3.12".into(),
                        conda_subdir: "linux-64".into(),
                        max_glibc: None,
                    },
                    &exclude,
                    "0.11.15",
                )
            })
        }
    }

    fn auto_route_req() -> UvClosureRequest {
        UvClosureRequest {
            bundle: "tiny-pack".into(),
            python_version: "3.12".into(),
            conda_subdir: "linux-64".into(),
            dependencies: vec!["mujoco==3.5.0".into()],
            dependency_provenance: BTreeMap::new(),
            constraints: ConstraintSet::default(),
            overrides: vec![],
            no_emit_packages: vec![],
            index_urls: vec!["https://pypi.org/simple/".into()],
            built_wheel_sources: BTreeMap::new(),
            explicit_pins: BTreeMap::new(),
            workspace_owned: WorkspaceOwnedPlan::default(),
            offline: false,
        }
    }

    fn auto_route_opts() -> AutoRouteOptions {
        AutoRouteOptions {
            enabled: true,
            keep_pypi: BTreeSet::new(),
            force_conda: BTreeSet::new(),
            // mujoco is the bundle's own root entry: never routed.
            protected: BTreeSet::from(["mujoco".to_string()]),
            name_map: BTreeMap::new(),
            abi_anchor_pins: BTreeMap::new(),
            workspace_conda_versions: BTreeMap::new(),
            ..Default::default()
        }
    }

    /// The core loop: numpy exists on a channel at the resolved version
    /// -> excluded from the closure, pinned as a constraint, recorded as
    /// auto-routed; the loop re-locks once and reaches fixpoint.
    #[tokio::test]
    async fn auto_route_routes_hit_and_reaches_fixpoint() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut req = auto_route_req();
        req.dependencies.push("numpy>=2,<3".to_string());
        let mut hits = BTreeMap::new();
        hits.insert(
            "numpy".to_string(),
            RouteProbeHit {
                conda_version: "2.1.0".into(),
                channel: "https://conda.anaconda.org/conda-forge/linux-64".into(),
                depends: Vec::new(),
            },
        );
        let closure = auto_route_fixpoint(
            &req,
            &auto_route_opts(),
            canned_solve(Arc::clone(&calls)),
            canned_probe(hits),
        )
        .await
        .unwrap();

        // numpy moved to conda; typing-extensions (no conda hit) and the
        // protected root (mujoco) stay.
        let names: Vec<&str> = closure.wheels.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, vec!["typing-extensions", "mujoco"]);
        assert_eq!(closure.auto_routed.len(), 1);
        let r = &closure.auto_routed[0];
        assert_eq!(r.pypi_name, "numpy");
        assert_eq!(r.conda_name, "numpy");
        assert_eq!(r.pypi_version, "2.1.0");
        assert_eq!(r.conda_version, "2.1.0");
        assert!(r.channel.contains("conda-forge"));
        assert_eq!(
            r.input_requirements,
            vec![AutoRouteInputRequirement {
                specifiers: uv_pep508::uv_pep440::VersionSpecifiers::from_str(">=2,<3")
                    .unwrap()
                    .to_string(),
                source: "uv root requirement `numpy>=2,<3`".to_string(),
                provenance: Provenance::UvRoot,
                role: AutoRouteInputRole::Requirement,
            }]
        );

        // Initial lock + one re-lock after routing; round 2 found
        // nothing new (no third solve).
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        // The re-lock saw the exclusion AND the exact-version constraint
        // with auto-route provenance.
        let relock = &calls[1];
        assert!(relock.no_emit_packages.contains(&"numpy".to_string()));
        assert!(
            relock
                .constraints
                .constraints
                .contains(&"numpy==2.1.0".to_string())
        );
        let prov = &relock.constraints.provenance["numpy"];
        assert_eq!(prov.source, "auto-route");
        assert_eq!(prov.conda_name, "numpy");
        assert_eq!(prov.conda_version, "==2.1.0");
        assert_eq!(prov.provenance, Provenance::PriorSelection);
    }

    #[test]
    fn uv_dependency_graph_retains_transitive_lock_adjacency() {
        let uv_lock = r#"
            version = 1
            revision = 3
            requires-python = ">=3.12,<3.13"

            [[package]]
            name = "dex-retargeting"
            version = "0"
            dependencies = [
                { name = "pin" },
            ]

            [[package]]
            name = "pin"
            version = "2.7.0"
            dependencies = [
                { name = "cmeel_boost" },
            ]

            [[package]]
            name = "cmeel_boost"
            version = "1.90.0"
            dependencies = [
                { name = "NumPy" },
            ]

            [[package]]
            name = "NumPy"
            version = "2.3.1"
        "#;

        let graph = parse_uv_dependency_graph(uv_lock, &marker_target("3.12", "linux-64")).unwrap();
        assert_eq!(
            graph.edges,
            BTreeSet::from([
                UvDependencyEdge {
                    parent: "cmeel-boost".to_string(),
                    child: "numpy".to_string(),
                },
                UvDependencyEdge {
                    parent: "dex-retargeting".to_string(),
                    child: "pin".to_string(),
                },
                UvDependencyEdge {
                    parent: "pin".to_string(),
                    child: "cmeel-boost".to_string(),
                },
            ])
        );
        assert_eq!(
            graph.selected_versions,
            BTreeMap::from([
                ("cmeel-boost".to_string(), "1.90.0".to_string()),
                ("dex-retargeting".to_string(), "0".to_string()),
                ("numpy".to_string(), "2.3.1".to_string()),
                ("pin".to_string(), "2.7.0".to_string()),
            ])
        );
    }

    #[test]
    fn uv_dependency_graph_rejects_canonical_package_forks() {
        let uv_lock = r#"
            version = 1

            [[package]]
            name = "cmeel_boost"
            version = "1.89.0"
            source = { registry = "https://one.invalid/simple" }

            [[package]]
            name = "cmeel-boost"
            version = "1.90.0"
            source = { registry = "https://two.invalid/simple" }
        "#;

        let error =
            parse_uv_dependency_graph(uv_lock, &marker_target("3.12", "linux-64")).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("canonical package `cmeel-boost`"),
            "{message}"
        );
        assert!(message.contains("multiple package records"), "{message}");
        assert!(message.contains("ambiguous"), "{message}");
    }

    #[test]
    fn uv_dependency_graph_selects_active_package_resolution_marker_variant() {
        let uv_lock = r#"
            version = 1

            [[package]]
            name = "forked_name"
            version = "1.0"
            resolution-markers = ["sys_platform == 'win32'"]
            dependencies = [
                { name = "inactive-child" },
            ]

            [[package]]
            name = "forked-name"
            version = "2.0"
            resolution-markers = ["sys_platform == 'linux'"]
            dependencies = [
                { name = "active-child" },
            ]

            [[package]]
            name = "inactive-child"
            version = "1.0"

            [[package]]
            name = "active-child"
            version = "1.0"
        "#;

        let graph = parse_uv_dependency_graph(uv_lock, &marker_target("3.12", "linux-64")).unwrap();
        assert_eq!(
            graph
                .selected_versions
                .get("forked-name")
                .map(String::as_str),
            Some("2.0")
        );
        assert!(graph.edges.contains(&UvDependencyEdge {
            parent: "forked-name".to_string(),
            child: "active-child".to_string(),
        }));
        assert!(
            !graph
                .edges
                .iter()
                .any(|edge| edge.child == "inactive-child")
        );
    }

    #[test]
    fn uv_dependency_graph_evaluates_target_markers_and_requested_extras() {
        let uv_lock = r#"
            version = 1

            [[package]]
            name = "root"
            version = "0"
            dependencies = [
                { name = "pin", extra = ["boost"] },
                { name = "wrong-platform", marker = "sys_platform == 'win32'" },
                "string-marked ; sys_platform == 'linux'",
            ]

            [[package]]
            name = "pin"
            version = "2.7.0"

            [package.optional-dependencies]
            boost = [
                { name = "cmeel-boost" },
                { name = "marked-extra", marker = "python_version < '3.12'" },
            ]

            [[package]]
            name = "cmeel-boost"
            version = "1.90.0"

            [[package]]
            name = "wrong-platform"
            version = "1.0.0"

            [[package]]
            name = "marked-extra"
            version = "1.0.0"

            [[package]]
            name = "string-marked"
            version = "1.0.0"
        "#;

        let graph = parse_uv_dependency_graph(uv_lock, &marker_target("3.12", "linux-64")).unwrap();
        assert!(graph.edges.contains(&UvDependencyEdge {
            parent: "root".to_string(),
            child: "pin".to_string(),
        }));
        assert!(graph.edges.contains(&UvDependencyEdge {
            parent: "pin".to_string(),
            child: "cmeel-boost".to_string(),
        }));
        assert!(graph.edges.contains(&UvDependencyEdge {
            parent: "root".to_string(),
            child: "string-marked".to_string(),
        }));
        assert!(
            !graph
                .edges
                .iter()
                .any(|edge| edge.child == "wrong-platform" || edge.child == "marked-extra")
        );
    }

    #[test]
    fn ambiguous_uv_dependency_graph_is_diagnostic_fail_soft() {
        let uv_lock = r#"
            version = 1

            [[package]]
            name = "forked_name"
            version = "1.0"

            [[package]]
            name = "forked-name"
            version = "2.0"
        "#;

        let (graph, owned_drops) = closure_metadata_from_lock(&auto_route_req(), uv_lock).unwrap();
        assert_eq!(graph, UvDependencyGraph::default());
        assert!(owned_drops.is_empty());
    }

    #[test]
    fn workspace_owned_validated_route_becomes_auto_drop() {
        let mut req = auto_route_req();
        req.workspace_owned.providers.insert(
            PypiKey::from_pypi("numpy"),
            WorkspaceOwnedProvider::WorkspaceConda {
                conda_name: CondaName::new("numpy"),
                version: "2.1.0".to_string(),
                provenance: Provenance::WorkspaceCondaFact("precise-consuming-envs".to_string()),
            },
        );
        let uv_lock = r#"
            version = 1
            revision = 3
            requires-python = ">=3.12,<3.13"

            [[package]]
            name = "numpy"
            version = "2.1.0"
            source = { registry = "https://example.invalid/simple" }
        "#;
        assert_eq!(
            workspace_owned_drops_from_lock(&req, uv_lock).unwrap(),
            BTreeSet::from(["numpy".to_string()])
        );
    }

    #[test]
    fn workspace_owned_drop_matches_normalized_pep440_version() {
        let mut req = auto_route_req();
        req.workspace_owned.providers.insert(
            PypiKey::from_pypi("provider"),
            WorkspaceOwnedProvider::WorkspaceConda {
                conda_name: CondaName::new("provider-conda"),
                version: "1.0-1".to_string(),
                provenance: Provenance::WorkspaceCondaFact("precise-consuming-envs".to_string()),
            },
        );
        let uv_lock = r#"
            version = 1
            revision = 3
            requires-python = ">=3.12,<3.13"

            [[package]]
            name = "provider"
            version = "1.0.post1"
            source = { registry = "https://example.invalid/simple" }
        "#;
        assert_eq!(
            workspace_owned_drops_from_lock(&req, uv_lock).unwrap(),
            BTreeSet::from(["provider".to_string()])
        );
    }

    /// `keep-pypi` names are never routed (and never probed).
    #[tokio::test]
    async fn auto_route_respects_keep_pypi() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut hits = BTreeMap::new();
        hits.insert(
            "numpy".to_string(),
            RouteProbeHit {
                conda_version: "2.1.0".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        );
        let mut opts = auto_route_opts();
        opts.keep_pypi.insert("numpy".to_string());
        let closure = auto_route_fixpoint(
            &auto_route_req(),
            &opts,
            canned_solve(Arc::clone(&calls)),
            canned_probe(hits),
        )
        .await
        .unwrap();
        assert!(closure.auto_routed.is_empty());
        assert!(closure.wheels.iter().any(|w| w.name == "numpy"));
        // Fixpoint on round 1 with zero routes: no re-lock.
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn genuine_conflict_surfaces_uv_error() {
        let mut opts = auto_route_opts();
        opts.keep_pypi.insert("flatdict".to_string());
        let error = auto_route_fixpoint_checked(
            &auto_route_req(),
            &opts,
            |_request| {
                Box::pin(async {
                    bail!("uv lock failed: authoritative requirement A conflicts with B")
                })
            },
            |_name, _spec| Box::pin(async { None }),
            |_| Box::pin(async { CoInstallVerdict::Sat }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "uv lock failed: authoritative requirement A conflicts with B"
        );
        assert!(!error.to_string().contains("PyPI restore"));
    }

    /// Root entries (protected) are never routed even on a conda hit.
    #[tokio::test]
    async fn auto_route_never_routes_protected_roots() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut hits = BTreeMap::new();
        hits.insert(
            "mujoco".to_string(),
            RouteProbeHit {
                conda_version: "3.5.0".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        );
        let closure = auto_route_fixpoint(
            &auto_route_req(),
            &auto_route_opts(),
            canned_solve(Arc::clone(&calls)),
            canned_probe(hits),
        )
        .await
        .unwrap();
        assert!(closure.auto_routed.is_empty());
        assert!(closure.wheels.iter().any(|w| w.name == "mujoco"));
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    /// `auto-route = false`: one solve, no probing effects, empty record.
    #[tokio::test]
    async fn auto_route_disabled_is_single_solve() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut hits = BTreeMap::new();
        hits.insert(
            "numpy".to_string(),
            RouteProbeHit {
                conda_version: "2.1.0".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        );
        let mut opts = auto_route_opts();
        opts.enabled = false;
        let closure = auto_route_fixpoint(
            &auto_route_req(),
            &opts,
            canned_solve(Arc::clone(&calls)),
            canned_probe(hits),
        )
        .await
        .unwrap();
        assert!(closure.auto_routed.is_empty());
        assert!(closure.wheels.iter().any(|w| w.name == "numpy"));
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn mapped_underscored_conda_target_probes_raw() {
        let closure = parse_pylock_closure(
            PYLOCK_FIXTURE,
            &target("3.12", "linux-64"),
            &BTreeSet::new(),
            "x",
        )
        .unwrap();
        let req = auto_route_req();
        let mut opts = auto_route_opts();
        opts.name_map = mapped_name_map(&[("numpy", "cuda-nvcc_linux-64")]);

        let probes = auto_route_probe_specs(&closure, &req, &opts, &[]);
        assert!(
            probes.contains(&("cuda-nvcc_linux-64".to_string(), "==2.1.0".to_string())),
            "mapped conda targets must reach the probe in their raw spelling: {probes:?}"
        );
        assert!(
            probes.iter().all(|(name, _)| name != "cuda-nvcc-linux-64"),
            "a PyPI identity key must never become a conda probe name: {probes:?}"
        );

        let hits = BTreeMap::from([(
            "cuda-nvcc_linux-64".to_string(),
            RouteProbeHit {
                conda_version: "2.1.0".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        )]);
        let routes = plan_auto_route_round(&closure, &req, &opts, &[], &hits).unwrap();
        let numpy = routes
            .iter()
            .find(|route| route.pypi_name == "numpy")
            .expect("the raw underscored target should route on its matching hit");
        assert_eq!(numpy.conda_name, "cuda-nvcc_linux-64");
    }

    #[test]
    fn disabled_name_map_target_is_neither_probed_nor_routed() {
        let closure = parse_pylock_closure(
            PYLOCK_FIXTURE,
            &target("3.12", "linux-64"),
            &BTreeSet::new(),
            "x",
        )
        .unwrap();
        let req = auto_route_req();
        let mut opts = auto_route_opts();
        opts.name_map
            .insert(PypiKey::from_pypi("numpy"), CondaTarget::Disabled);

        let probes = auto_route_probe_specs(&closure, &req, &opts, &[]);
        assert!(
            probes.iter().all(|(name, _)| name != "numpy"),
            "disabled names must not be probed: {probes:?}"
        );
        let hits = BTreeMap::from([(
            "numpy".to_string(),
            RouteProbeHit {
                conda_version: "2.1.0".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        )]);
        let routes = plan_auto_route_round(&closure, &req, &opts, &[], &hits).unwrap();
        assert!(routes.iter().all(|route| route.pypi_name != "numpy"));
    }

    /// The name-map is honored: `torch` routes via conda's `pytorch`.
    #[tokio::test]
    async fn auto_route_maps_pypi_to_conda_names() {
        let pylock = r#"
[[packages]]
name = "torch"
version = "2.10.0"
[[packages.wheels]]
name = "torch-2.10.0-cp312-cp312-manylinux_2_28_x86_64.whl"
url = "https://files.pythonhosted.org/torch-2.10.0-cp312-cp312-manylinux_2_28_x86_64.whl"
[packages.wheels.hashes]
sha256 = "1111111111111111111111111111111111111111111111111111111111111111"
"#;
        let calls = Arc::new(Mutex::new(Vec::<UvClosureRequest>::new()));
        let solve = {
            let calls = Arc::clone(&calls);
            move |r: UvClosureRequest| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    calls.lock().unwrap().push(r.clone());
                    let exclude: BTreeSet<String> = r
                        .no_emit_packages
                        .iter()
                        .map(|n| canonical_conda_name(n))
                        .collect();
                    parse_pylock_closure(pylock, &target("3.12", "linux-64"), &exclude, "0.11.15")
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let mut hits = BTreeMap::new();
        hits.insert(
            "pytorch".to_string(),
            RouteProbeHit {
                conda_version: "2.10.0".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        );
        let mut opts = auto_route_opts();
        opts.name_map = mapped_name_map(&[("torch", "pytorch")]);
        let closure = auto_route_fixpoint(&auto_route_req(), &opts, solve, canned_probe(hits))
            .await
            .unwrap();
        assert_eq!(closure.auto_routed.len(), 1);
        assert_eq!(closure.auto_routed[0].pypi_name, "torch");
        assert_eq!(closure.auto_routed[0].conda_name, "pytorch");
        assert!(closure.wheels.is_empty(), "torch left the closure");
        // Constraint pins the PYPI name (uv-side), not the conda name.
        assert!(
            calls.lock().unwrap()[1]
                .constraints
                .constraints
                .contains(&"torch==2.10.0".to_string())
        );
    }

    /// Termination guard: a pathological solve that grows a NEW routable
    /// wheel every round must stop at AUTO_ROUTE_MAX_ROUNDS re-locks.
    #[tokio::test]
    async fn auto_route_terminates_at_round_cap() {
        let n_solves = Arc::new(Mutex::new(0usize));
        let solve = {
            let n_solves = Arc::clone(&n_solves);
            move |_r: UvClosureRequest| {
                let n_solves = Arc::clone(&n_solves);
                Box::pin(async move {
                    let mut n = n_solves.lock().unwrap();
                    *n += 1;
                    let round_id = *n;
                    // Every solve invents a fresh package, so every sweep
                    // finds something new to route.
                    Ok(UvClosure {
                        wheels: vec![LockWheel {
                            name: format!("gen{round_id}"),
                            version: "1.0".into(),
                            origin: Origin::Index,
                            filename: format!("gen{round_id}-1.0-py3-none-any.whl"),
                            url: Some("https://example.com/x.whl".into()),
                            sha256: Some("00".repeat(32)),
                            requires_dist: vec![],
                            must_ship: false,
                            upstream_url: None,
                            git_source: None,
                            sdist_source: None,
                        }],
                        pins: BTreeMap::new(),
                        uv_version: "0.11.15".into(),
                        auto_routed: vec![],
                        auto_dropped: BTreeSet::new(),
                        effective_input_requirements: None,
                        dependency_graph: UvDependencyGraph::default(),
                    })
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        // Probe hits EVERYTHING.
        let probe = |name: String, _spec: String| {
            Box::pin(async move {
                Some(RouteProbeHit {
                    conda_version: "1.0".into(),
                    channel: format!("c/{name}"),
                    depends: Vec::new(),
                })
            }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let closure = auto_route_fixpoint(&auto_route_req(), &auto_route_opts(), solve, probe)
            .await
            .unwrap();
        // Initial solve + exactly AUTO_ROUTE_MAX_ROUNDS re-locks.
        assert_eq!(*n_solves.lock().unwrap(), 1 + AUTO_ROUTE_MAX_ROUNDS);
        assert_eq!(closure.auto_routed.len(), AUTO_ROUTE_MAX_ROUNDS);
    }

    /// Within one round, every candidate's repodata lookup is issued
    /// CONCURRENTLY (16-way `buffer_unordered`), and the whole batch is
    /// collected before any re-lock. Six candidates whose probes each
    /// park on a timer must overlap; a serial sweep would show
    /// max-in-flight == 1.
    #[tokio::test]
    async fn auto_route_probes_run_concurrently_within_a_round() {
        let n_solves = Arc::new(Mutex::new(0usize));
        let solve = {
            let n_solves = Arc::clone(&n_solves);
            move |_r: UvClosureRequest| {
                let n_solves = Arc::clone(&n_solves);
                Box::pin(async move {
                    *n_solves.lock().unwrap() += 1;
                    let wheels = (0..6)
                        .map(|i| LockWheel {
                            name: format!("p{i}"),
                            version: "1.0".into(),
                            origin: Origin::Index,
                            filename: format!("p{i}-1.0-py3-none-any.whl"),
                            url: Some("https://example.com/x.whl".into()),
                            sha256: Some("00".repeat(32)),
                            requires_dist: vec![],
                            must_ship: false,
                            upstream_url: None,
                            git_source: None,
                            sdist_source: None,
                        })
                        .collect();
                    Ok(UvClosure {
                        wheels,
                        pins: BTreeMap::new(),
                        uv_version: "0.11.15".into(),
                        auto_routed: vec![],
                        auto_dropped: BTreeSet::new(),
                        effective_input_requirements: None,
                        dependency_graph: UvDependencyGraph::default(),
                    })
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        // (in_flight, max_in_flight, total_calls)
        let gauge = Arc::new(Mutex::new((0usize, 0usize, 0usize)));
        let probe = {
            let gauge = Arc::clone(&gauge);
            move |_name: String, _spec: String| {
                let gauge = Arc::clone(&gauge);
                Box::pin(async move {
                    {
                        let mut g = gauge.lock().unwrap();
                        g.0 += 1;
                        g.1 = g.1.max(g.0);
                        g.2 += 1;
                    }
                    // Park so overlapping probes are observable.
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    gauge.lock().unwrap().0 -= 1;
                    None // no hits -> single round, no re-lock
                }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
            }
        };
        let closure = auto_route_fixpoint(&auto_route_req(), &auto_route_opts(), solve, probe)
            .await
            .unwrap();
        assert!(closure.auto_routed.is_empty());
        let (_, max_in_flight, total) = *gauge.lock().unwrap();
        assert_eq!(total, 6, "every candidate probed exactly once");
        assert!(
            max_in_flight >= 2,
            "probes must overlap within a round (max in-flight {max_in_flight})"
        );
        // The whole batch completed with NO intervening re-lock.
        assert_eq!(*n_solves.lock().unwrap(), 1);
    }

    /// The pure planner: an already-excluded (`retread-conda-deps`) name
    /// is not re-routed, and identity fallback applies without a map.
    #[test]
    fn plan_auto_route_round_skips_already_excluded() {
        let mut req = auto_route_req();
        req.no_emit_packages.push("numpy".into());
        let exclude: BTreeSet<String> = req
            .no_emit_packages
            .iter()
            .map(|n| canonical_conda_name(n))
            .collect();
        let closure =
            parse_pylock_closure(PYLOCK_FIXTURE, &target("3.12", "linux-64"), &exclude, "x")
                .unwrap();
        let mut hits = BTreeMap::new();
        for n in ["numpy", "typing-extensions"] {
            hits.insert(
                n.to_string(),
                RouteProbeHit {
                    conda_version: "1".into(),
                    channel: "c/linux-64".into(),
                    depends: Vec::new(),
                },
            );
        }
        let routes = plan_auto_route_round(&closure, &req, &auto_route_opts(), &[], &hits).unwrap();
        let names: Vec<&str> = routes.iter().map(|r| r.pypi_name.as_str()).collect();
        assert_eq!(names, vec!["typing-extensions"]);
    }

    /// v4.6 Part A: the routing-policy decision function. Minimal admits
    /// only the ABI/binary whitelist (either name side), route-include
    /// entries, and force-conda entries; aggressive is legacy admit-all.
    #[test]
    fn route_policy_minimal_admits_only_whitelist_includes_and_force_conda() {
        let mut opts = AutoRouteOptions {
            route_policy: crate::config::RoutePolicy::Minimal,
            ..Default::default()
        };
        for (pypi, conda) in [
            ("python", "python"),
            ("torch", "pytorch-gpu"),
            ("pytorch", "pytorch"),
            ("torchvision", "torchvision"),
            ("torchaudio", "torchaudio"),
            ("cuda-version", "cuda-version"),
            ("cudatoolkit", "cudatoolkit"),
            // conda-side spelling alone suffices (name-map edge).
            ("some-pypi-alias", "cuda-toolkit"),
        ] {
            assert!(
                route_policy_admits(pypi, conda, &opts),
                "whitelist must admit ({pypi}, {conda})"
            );
        }
        for n in [
            "wrapt",
            "fsspec",
            "huggingface-hub",
            "grpcio",
            "cycler",
            "dm-tree",
            "moviepy",
            "matplotlib",
            "tensordict",
        ] {
            assert!(!route_policy_admits(n, n, &opts), "minimal must refuse {n}");
        }
        opts.route_include.insert("grpcio".to_string());
        assert!(route_policy_admits("grpcio", "grpcio", &opts));
        opts.force_conda.insert("mujoco".to_string());
        assert!(route_policy_admits("mujoco", "mujoco", &opts));
    }

    #[test]
    fn route_policy_aggressive_is_legacy_admit_all() {
        let opts = AutoRouteOptions::default();
        assert_eq!(
            opts.route_policy,
            crate::config::RoutePolicy::Aggressive,
            "bare test/probe construction keeps legacy sweep semantics"
        );
        assert!(route_policy_admits("wrapt", "wrapt", &opts));
        assert!(route_policy_admits(
            "anything-at-all",
            "anything-at-all",
            &opts
        ));
    }

    /// v4.6 Part A at the sweep level: under Minimal, a conda-available
    /// non-whitelisted wheel is NOT routed (ships as a wheel) and is not
    /// even probed; whitelisted/include-listed candidates still route.
    #[test]
    fn plan_auto_route_round_minimal_policy_refuses_non_whitelisted() {
        let req = auto_route_req();
        let closure = parse_pylock_closure(
            PYLOCK_FIXTURE,
            &target("3.12", "linux-64"),
            &BTreeSet::new(),
            "x",
        )
        .unwrap();
        let mut hits = BTreeMap::new();
        for n in ["numpy", "typing-extensions"] {
            hits.insert(
                n.to_string(),
                RouteProbeHit {
                    conda_version: "1".into(),
                    channel: "c/linux-64".into(),
                    depends: Vec::new(),
                },
            );
        }
        let mut opts = auto_route_opts();
        opts.route_policy = crate::config::RoutePolicy::Minimal;
        // Neither numpy nor typing-extensions is whitelist material.
        let routes = plan_auto_route_round(&closure, &req, &opts, &[], &hits).unwrap();
        assert!(
            routes.is_empty(),
            "minimal policy must refuse non-whitelisted routes: {routes:?}"
        );
        let probes = auto_route_probe_specs(&closure, &req, &opts, &[]);
        assert!(
            probes.is_empty(),
            "refused candidates must not be probed: {probes:?}"
        );
        // The include list re-admits a name.
        opts.route_include.insert("numpy".to_string());
        let routes = plan_auto_route_round(&closure, &req, &opts, &[], &hits).unwrap();
        let names: Vec<&str> = routes.iter().map(|r| r.pypi_name.as_str()).collect();
        assert_eq!(names, vec!["numpy"]);
        let probes = auto_route_probe_specs(&closure, &req, &opts, &[]);
        assert!(
            probes.iter().all(|(n, _)| n == "numpy"),
            "only include-listed candidates probed: {probes:?}"
        );
    }

    /// Run-15 shape, mocked at the repodata layer: conda `moviepy`'s own
    /// recipe still says `pillow <11.0,>=9.2.0`, but the uv closure
    /// already locked `pillow==11.3.0` (uv's legal PyPI-truth pick,
    /// `moviepy 2.2.1`'s PyPI metadata allows `pillow<12`). The
    /// contradiction must refuse the route.
    #[test]
    fn route_metadata_consistent_rejects_conda_forge_metadata_skew() {
        let mut locked = BTreeMap::new();
        locked.insert("pillow".to_string(), "11.3.0".to_string());
        let err = route_metadata_consistent(
            "moviepy",
            "2.2.1",
            &["pillow <11.0,>=9.2.0".to_string()],
            &locked,
            &BTreeMap::new(),
        )
        .unwrap_err();
        assert!(err.contains("pillow"), "reason should name pillow: {err}");
        assert!(
            err.contains("11.3.0"),
            "reason should cite the locked version: {err}"
        );
    }

    /// Same shape, but the closure's locked pillow version DOES satisfy
    /// the conda recipe's range -- no contradiction, route proceeds.
    #[test]
    fn route_metadata_consistent_accepts_matching_metadata() {
        let mut locked = BTreeMap::new();
        locked.insert("pillow".to_string(), "10.4.0".to_string());
        assert_eq!(
            route_metadata_consistent(
                "moviepy",
                "2.2.1",
                &["pillow <11.0,>=9.2.0".to_string()],
                &locked,
                &BTreeMap::new(),
            ),
            Ok(())
        );
    }

    /// A depends entry naming something the closure never locked at all
    /// (or an unparseable/`*` spec) is skipped, not treated as a
    /// contradiction -- this check only ever refuses on a PROVABLE
    /// mismatch.
    #[test]
    fn route_metadata_consistent_skips_unknown_and_wildcard_deps() {
        let locked = BTreeMap::new();
        assert_eq!(
            route_metadata_consistent(
                "moviepy",
                "2.2.1",
                &["pillow <11.0,>=9.2.0".to_string(), "numpy *".to_string()],
                &locked,
                &BTreeMap::new(),
            ),
            Ok(())
        );
    }

    /// Run 16c gap: a routed build's conda depend names a conda-ONLY ABI
    /// anchor (`cuda-version`) the pypi closure never locks. The workspace
    /// pins that anchor to an incompatible exact version -- the route must
    /// be refused, closing the hole that let `triton ==3.6.0` (needing
    /// `cuda-version >=12.9,<13`) route against a cuda-12.8 env.
    #[test]
    fn route_metadata_consistent_rejects_conda_only_abi_anchor_violation() {
        let mut anchors = BTreeMap::new();
        anchors.insert("cuda-version".to_string(), "==12.8".to_string());
        let err = route_metadata_consistent(
            "triton",
            "3.6.0",
            &["cuda-version >=12.9,<13".to_string()],
            &BTreeMap::new(), // cuda-version is never in the pypi closure
            &anchors,
        )
        .unwrap_err();
        assert!(
            err.contains("cuda-version"),
            "reason should name the anchor: {err}"
        );
    }

    /// Same anchor, but the routed build's requirement DOES admit the
    /// exact workspace pin -- no contradiction, route proceeds.
    #[test]
    fn route_metadata_consistent_accepts_satisfiable_abi_anchor() {
        let mut anchors = BTreeMap::new();
        anchors.insert("cuda-version".to_string(), "==12.8".to_string());
        assert_eq!(
            route_metadata_consistent(
                "triton",
                "3.4.0",
                &["cuda-version >=12.8,<13".to_string()],
                &BTreeMap::new(),
                &anchors,
            ),
            Ok(())
        );
    }

    /// A RANGE workspace anchor pin never arms the ABI-anchor check (the
    /// env might still pick a version inside both ranges) -- only an exact
    /// pin yields a provable contradiction.
    #[test]
    fn route_metadata_consistent_range_anchor_pin_is_not_armed() {
        let mut anchors = BTreeMap::new();
        anchors.insert("cuda-version".to_string(), ">=12.8,<13".to_string());
        assert_eq!(
            route_metadata_consistent(
                "triton",
                "3.6.0",
                &["cuda-version >=12.9,<13".to_string()],
                &BTreeMap::new(),
                &anchors,
            ),
            Ok(())
        );
    }

    /// Run-17 gap: the routed build's depend line carries a conda BUILD
    /// string after the version (`python_abi 3.13.* *_cp313`), the real
    /// shape every python_abi depend takes. A 2-way split left
    /// `"3.13.* *_cp313"` as the spec, which `VersionSpec::from_str`
    /// cannot parse, so the check silently skipped and let
    /// `pandas==3.0.3` (needing `python_abi 3.13.*`) route into a
    /// python-3.11 env. The 3-way split (matching `split_conda_dep_line`)
    /// must strip the build field and let the anchor contradiction fire.
    #[test]
    fn route_metadata_consistent_rejects_abi_anchor_with_build_string() {
        let mut anchors = BTreeMap::new();
        anchors.insert("python_abi".to_string(), "==3.11".to_string());
        let err = route_metadata_consistent(
            "pandas",
            "3.0.3",
            &["python_abi 3.13.* *_cp313".to_string()],
            &BTreeMap::new(),
            &anchors,
        )
        .unwrap_err();
        assert!(
            err.contains("python-abi") || err.contains("python_abi"),
            "reason should name the python_abi anchor: {err}"
        );
    }

    /// Same build-string shape, but the requirement DOES admit the
    /// workspace's exact anchor pin -- route proceeds (build string is
    /// discarded, not treated as part of the version spec).
    #[test]
    fn route_metadata_consistent_accepts_abi_anchor_with_build_string() {
        let mut anchors = BTreeMap::new();
        anchors.insert("python_abi".to_string(), "==3.11".to_string());
        assert_eq!(
            route_metadata_consistent(
                "pandas",
                "2.2.0",
                &["python_abi 3.11.* *_cp311".to_string()],
                &BTreeMap::new(),
                &anchors,
            ),
            Ok(())
        );
    }

    /// End-to-end through the real planner: a probe hit whose `depends`
    /// contradicts the closure's own locked pillow version is refused --
    /// the candidate is never routed, even though the probe found it on
    /// a channel.
    #[test]
    fn plan_auto_route_round_refuses_metadata_skewed_route() {
        let mut req = auto_route_req();
        let exclude: BTreeSet<String> = BTreeSet::new();
        let mut closure =
            parse_pylock_closure(PYLOCK_FIXTURE, &target("3.12", "linux-64"), &exclude, "x")
                .unwrap();
        closure
            .pins
            .insert("pillow".to_string(), "11.3.0".to_string());
        req.no_emit_packages.clear();
        let mut hits = BTreeMap::new();
        hits.insert(
            "numpy".to_string(),
            RouteProbeHit {
                conda_version: "2.1.0".into(),
                channel: "c/linux-64".into(),
                depends: vec!["pillow <11.0,>=9.2.0".to_string()],
            },
        );
        hits.insert(
            "typing-extensions".to_string(),
            RouteProbeHit {
                conda_version: "4.12.2".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        );
        let routes = plan_auto_route_round(&closure, &req, &auto_route_opts(), &[], &hits).unwrap();
        let names: Vec<&str> = routes.iter().map(|r| r.pypi_name.as_str()).collect();
        assert_eq!(
            names,
            vec!["typing-extensions"],
            "numpy's route must be refused (metadata skew); typing-extensions unaffected"
        );
    }

    // ---- live subprocess (network) ---------------------------------------

    /// Live-network smoke: requires uv on PATH + PyPI reachability.
    /// Run manually: `cargo test uv_closure -- --ignored`.
    #[tokio::test]
    #[ignore = "requires network + uv on PATH"]
    async fn live_uv_lock_smoke() {
        let tmp =
            std::env::temp_dir().join(format!("retread-uv-closure-smoke-{}", std::process::id()));
        let req = UvClosureRequest {
            bundle: "smoke".into(),
            python_version: "3.12".into(),
            conda_subdir: "linux-64".into(),
            dependencies: vec!["typing-extensions==4.12.2".into()],
            dependency_provenance: BTreeMap::new(),
            constraints: ConstraintSet::default(),
            overrides: vec![],
            no_emit_packages: vec![],
            index_urls: vec!["https://pypi.org/simple/".into()],
            built_wheel_sources: BTreeMap::new(),
            explicit_pins: BTreeMap::new(),
            workspace_owned: WorkspaceOwnedPlan::default(),
            offline: false,
        };
        let closure = compute_closure(
            &req,
            &tmp.join("project"),
            &tmp.join("uv-cache"),
            None,
            crate::config::SdistBuildPolicy::Auto,
        )
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(
            closure.pins.get("typing-extensions").map(String::as_str),
            Some("4.12.2")
        );
        assert_eq!(closure.wheels.len(), 1);
        assert!(closure.wheels[0].sha256.is_some());
    }

    /// Live-network auto-route smoke: uv on PATH + PyPI + conda-forge
    /// repodata. python-dateutil's closure pulls `six`, which conda-forge
    /// carries at the same version — the loop must route it.
    /// Run manually: `cargo test uv_closure -- --ignored`.
    #[tokio::test]
    #[ignore = "requires network + uv on PATH + conda-forge repodata"]
    async fn live_auto_route_six_via_conda_forge() {
        use rattler_conda_types::ChannelUrl;
        let tmp =
            std::env::temp_dir().join(format!("retread-auto-route-smoke-{}", std::process::id()));
        let req = UvClosureRequest {
            bundle: "smoke-autoroute".into(),
            python_version: "3.12".into(),
            conda_subdir: "linux-64".into(),
            dependencies: vec!["python-dateutil==2.9.0.post0".into()],
            dependency_provenance: BTreeMap::new(),
            constraints: ConstraintSet::default(),
            overrides: vec![],
            no_emit_packages: vec![],
            index_urls: vec!["https://pypi.org/simple/".into()],
            built_wheel_sources: BTreeMap::new(),
            explicit_pins: BTreeMap::new(),
            workspace_owned: WorkspaceOwnedPlan::default(),
            offline: false,
        };
        let opts = AutoRouteOptions {
            enabled: true,
            keep_pypi: BTreeSet::new(),
            force_conda: BTreeSet::new(),
            protected: BTreeSet::from(["python-dateutil".to_string()]),
            name_map: BTreeMap::new(),
            abi_anchor_pins: BTreeMap::new(),
            workspace_conda_versions: BTreeMap::new(),
            ..Default::default()
        };
        let channels: Vec<ChannelUrl> = vec![ChannelUrl::from(
            url::Url::parse("https://conda.anaconda.org/conda-forge/").unwrap(),
        )];
        let project = tmp.join("project");
        let cache = tmp.join("uv-cache");
        let solve = {
            let project = project.clone();
            let cache = cache.clone();
            move |r: UvClosureRequest| {
                let project = project.clone();
                let cache = cache.clone();
                Box::pin(async move {
                    compute_closure(
                        &r,
                        &project,
                        &cache,
                        None,
                        crate::config::SdistBuildPolicy::Auto,
                    )
                    .await
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let probe = move |name: String, spec: String| {
            let channels = channels.clone();
            Box::pin(async move {
                crate::probe::find_route(&channels, &name, &spec, Some("3.12"))
                    .await
                    .map(|h| RouteProbeHit {
                        conda_version: h.version,
                        channel: h.channel,
                        depends: Vec::new(),
                    })
            }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let closure = auto_route_fixpoint(&req, &opts, solve, probe)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(
            closure.auto_routed.iter().any(|r| r.pypi_name == "six"),
            "six should auto-route to conda-forge; got {:?}",
            closure.auto_routed,
        );
        assert!(
            !closure.wheels.iter().any(|w| w.name == "six"),
            "six must leave the wheel closure"
        );
        assert!(
            closure.wheels.iter().any(|w| w.name == "python-dateutil"),
            "the protected root stays"
        );
    }

    // -- self-healing un-route (co-installability) ----------------------

    /// Unsat-reason name matching: exact-name occurrences in match-spec
    /// and filename forms hit; superstring package names do not.
    #[test]
    fn unsat_reason_name_matching_is_boundary_aware() {
        // match-spec form
        assert!(unsat_reason_names_package(
            "cryptography >=44.0.1 cannot be installed because cryptography ==44.0.0 is pinned",
            "cryptography"
        ));
        // filename form: name-version-build
        assert!(unsat_reason_names_package(
            "package aioboto3-15.1.0-pyhd8ed1ab_0 requires cryptography >=44.0.1",
            "aioboto3"
        ));
        // superstrings must not match
        assert!(!unsat_reason_names_package(
            "numpydoc ==1.6.0 cannot be installed",
            "numpy"
        ));
        assert!(!unsat_reason_names_package(
            "ray-core 2.7.0 requires grpcio",
            "ray"
        ));
        // ...but the filename form of the actual package still does
        assert!(unsat_reason_names_package(
            "package ray-2.7.0-py311_0 is excluded",
            "ray"
        ));
        // substrings-with-prefix must not match
        assert!(!unsat_reason_names_package(
            "aioboto3 ==15.1.0 conflicts",
            "boto3"
        ));
        // case-insensitive
        assert!(unsat_reason_names_package(
            "Numba ==0.59.1 requires llvmlite <0.43",
            "numba"
        ));
        // -/_/. normalization equivalence
        assert!(unsat_reason_names_package(
            "typing_extensions-4.12.2-pyhd8ed1ab_0 conflicts",
            "typing-extensions"
        ));
        assert!(unsat_reason_names_package(
            "ruamel-yaml >=0.18 cannot be installed",
            "ruamel.yaml"
        ));
        // python_abi must not match python
        assert!(!unsat_reason_names_package(
            "python_abi 3.12.* requires cpython",
            "python"
        ));
    }

    /// Canned co-solve keyed on the candidate conda-name set. Any set
    /// containing every name of a listed conflict returns that
    /// conflict's Unsat reasons; everything else is Sat.
    fn canned_co_solve(
        conflicts: Vec<(BTreeSet<String>, Vec<String>)>,
    ) -> impl Fn(Vec<AutoRoutedPackage>) -> futures::future::BoxFuture<'static, CoInstallVerdict>
    {
        move |candidate: Vec<AutoRoutedPackage>| {
            let names: BTreeSet<String> = candidate.iter().map(|r| r.conda_name.clone()).collect();
            let verdict = conflicts
                .iter()
                .find(|(set, _)| set.is_subset(&names))
                .map(|(_, reasons)| CoInstallVerdict::Unsat(reasons.clone()))
                .unwrap_or(CoInstallVerdict::Sat);
            Box::pin(async move { verdict })
        }
    }

    fn emitted_route(pypi_name: &str, conda_name: &str, spec: &str) -> CondaRouteSpec {
        CondaRouteSpec {
            pypi_name: PypiKey::from_pypi(pypi_name),
            conda_name: CondaName::new(conda_name),
            spec: spec.to_string(),
        }
    }

    fn fixture_route_co_solve(
        conflicts: Arc<Vec<BTreeSet<String>>>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
        delay: std::time::Duration,
    ) -> impl Fn(Vec<CondaRouteSpec>) -> futures::future::BoxFuture<'static, CoInstallVerdict> {
        move |routes: Vec<CondaRouteSpec>| {
            use std::sync::atomic::Ordering;

            calls.fetch_add(1, Ordering::SeqCst);
            let conflicts = Arc::clone(&conflicts);
            let names = routes
                .iter()
                .map(|route| route.conda_name.as_spec().to_string())
                .collect::<BTreeSet<_>>();
            Box::pin(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                if conflicts.iter().any(|core| core.is_subset(&names)) {
                    // Deliberately name no route: the fixture must exercise the
                    // core reducer rather than the singleton-reason shortcut.
                    CoInstallVerdict::Unsat(vec!["fixture graph conflict".to_string()])
                } else {
                    CoInstallVerdict::Sat
                }
            })
        }
    }

    fn route_selection_bytes(selection: &JointRouteSelection) -> Vec<u8> {
        let project = |routes: &[CondaRouteSpec]| {
            routes
                .iter()
                .map(|route| {
                    (
                        route.pypi_name.as_str().to_string(),
                        route.conda_name.as_spec().to_string(),
                        route.spec.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        serde_json::to_vec(&(project(&selection.accepted), project(&selection.rejected))).unwrap()
    }

    #[tokio::test]
    async fn rule2_bisect_matches_linear_on_multi_culprit_fixture_graphs() {
        let cases = [
            ("singleton", vec![BTreeSet::from(["dep-002".to_string()])]),
            (
                "independent-singletons",
                vec![
                    BTreeSet::from(["dep-003".to_string()]),
                    BTreeSet::from(["dep-026".to_string()]),
                ],
            ),
            (
                "cross-half-pair",
                vec![BTreeSet::from([
                    "dep-005".to_string(),
                    "dep-026".to_string(),
                ])],
            ),
            (
                "independent-pairs",
                vec![
                    BTreeSet::from(["dep-003".to_string(), "dep-010".to_string()]),
                    BTreeSet::from(["dep-021".to_string(), "dep-028".to_string()]),
                ],
            ),
            (
                "overlapping-cores",
                vec![
                    BTreeSet::from(["dep-003".to_string(), "dep-017".to_string()]),
                    BTreeSet::from(["dep-003".to_string(), "dep-029".to_string()]),
                ],
            ),
        ];

        for (case, conflict_sets) in cases {
            // Reverse order plus a duplicate proves both implementations see
            // the established BTree-sorted/deduplicated route order.
            let mut candidates = (0..32)
                .rev()
                .map(|index| {
                    let name = format!("dep-{index:03}");
                    emitted_route(&name, &name, "==1")
                })
                .collect::<Vec<_>>();
            candidates.push(emitted_route("dep-003", "dep-003", "==1"));
            let conflicts = Arc::new(conflict_sets);
            let linear_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let bisect_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let linear_oracle = fixture_route_co_solve(
                Arc::clone(&conflicts),
                linear_calls,
                std::time::Duration::ZERO,
            );
            let bisect_oracle =
                fixture_route_co_solve(conflicts, bisect_calls, std::time::Duration::ZERO);

            let linear = select_jointly_solvable_routes_linear_reference(
                Vec::new(),
                candidates.clone(),
                &linear_oracle,
            )
            .await
            .expect("fixture baseline is satisfiable");
            let bisect = select_jointly_solvable_routes_bisect_for_test(
                Vec::new(),
                candidates,
                &bisect_oracle,
                4,
            )
            .await
            .expect("fixture baseline is satisfiable");

            assert_eq!(bisect, linear, "selection drifted for {case}");
            assert_eq!(
                route_selection_bytes(&bisect),
                route_selection_bytes(&linear),
                "serialized route decision drifted for {case}",
            );
        }
    }

    #[tokio::test]
    async fn rule2_exact_unsat_nonmonotone_matches_linear_reference() {
        let candidates = (0..32)
            .map(|index| {
                let name = format!("dep-{index:03}");
                emitted_route(&name, &name, "==1")
            })
            .collect::<Vec<_>>();
        let right_half = (16..32)
            .map(|index| format!("dep-{index:03}"))
            .collect::<BTreeSet<_>>();
        let high_quarter = (24..32)
            .map(|index| format!("dep-{index:03}"))
            .collect::<BTreeSet<_>>();
        let linear_oracle = {
            let right_half = right_half.clone();
            let high_quarter = high_quarter.clone();
            move |routes: Vec<CondaRouteSpec>| {
                let right_half = right_half.clone();
                let high_quarter = high_quarter.clone();
                async move {
                    let names = routes
                        .iter()
                        .map(|route| route.conda_name.as_spec().to_string())
                        .collect::<BTreeSet<_>>();
                    if right_half.is_subset(&names) {
                        CoInstallVerdict::Unsat(vec!["solver conflict".to_string()])
                    } else if names == high_quarter {
                        CoInstallVerdict::ExactUnsat(vec!["exact-only policy conflict".to_string()])
                    } else {
                        CoInstallVerdict::Sat
                    }
                }
            }
        };
        // The first half deletion is a genuine solver proof and mutates the
        // bisection core. A later exact-only/nonmonotone failure must discard
        // that mutation and replay the complete legacy scan.
        let bisect_events = Arc::new(Mutex::new(Vec::new()));
        let bisect_oracle = {
            let events = Arc::clone(&bisect_events);
            move |routes: Vec<CondaRouteSpec>| {
                let events = Arc::clone(&events);
                let right_half = right_half.clone();
                let high_quarter = high_quarter.clone();
                async move {
                    let names = routes
                        .iter()
                        .map(|route| route.conda_name.as_spec().to_string())
                        .collect::<BTreeSet<_>>();
                    let (event, verdict) = if routes.len() == 32 {
                        (
                            "full-unsat",
                            CoInstallVerdict::Unsat(vec!["solver conflict".to_string()]),
                        )
                    } else if names == right_half {
                        (
                            "bulk-unsat",
                            CoInstallVerdict::Unsat(vec!["solver conflict".to_string()]),
                        )
                    } else if names == high_quarter {
                        (
                            "exact-reset",
                            CoInstallVerdict::ExactUnsat(vec![
                                "exact-only policy conflict".to_string(),
                            ]),
                        )
                    } else if right_half.is_subset(&names) {
                        (
                            if routes.len() == 31 {
                                "full-replay"
                            } else {
                                "replay-unsat"
                            },
                            CoInstallVerdict::Unsat(vec!["solver conflict".to_string()]),
                        )
                    } else {
                        ("other", CoInstallVerdict::Sat)
                    };
                    events.lock().unwrap().push(event);
                    verdict
                }
            }
        };
        let linear = select_jointly_solvable_routes_linear_reference(
            Vec::new(),
            candidates.clone(),
            &linear_oracle,
        )
        .await
        .expect("fixture baseline is satisfiable");
        let bisect = select_jointly_solvable_routes_bisect_for_test(
            Vec::new(),
            candidates,
            &bisect_oracle,
            4,
        )
        .await
        .expect("fixture baseline is satisfiable");

        assert_eq!(bisect, linear);
        assert_eq!(
            route_selection_bytes(&bisect),
            route_selection_bytes(&linear),
        );
        let events = bisect_events.lock().unwrap();
        let bulk = events
            .iter()
            .position(|event| *event == "bulk-unsat")
            .expect("fixture must commit one bulk deletion");
        let reset = events
            .iter()
            .position(|event| *event == "exact-reset")
            .expect("fixture must hit an exact-only verdict after mutation");
        let replay = events
            .iter()
            .position(|event| *event == "full-replay")
            .expect("exact-only reset must replay deletion trials from the full core");
        assert!(
            bulk < reset && reset < replay,
            "bulk deletion must precede exact reset and full-core replay: {events:?}",
        );
    }

    #[tokio::test]
    async fn rule2_bisect_64_deps_two_culprits_reduces_probe_count() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let candidates = (0..64)
            .map(|index| {
                let name = format!("dep-{index:03}");
                emitted_route(&name, &name, "==1")
            })
            .collect::<Vec<_>>();
        let conflicts = Arc::new(vec![
            BTreeSet::from(["dep-017".to_string()]),
            BTreeSet::from(["dep-049".to_string()]),
        ]);
        let linear_calls = Arc::new(AtomicUsize::new(0));
        let bisect_calls = Arc::new(AtomicUsize::new(0));
        let delay = std::time::Duration::from_millis(1);
        let linear_oracle =
            fixture_route_co_solve(Arc::clone(&conflicts), Arc::clone(&linear_calls), delay);
        let bisect_oracle = fixture_route_co_solve(conflicts, Arc::clone(&bisect_calls), delay);

        let linear_started = std::time::Instant::now();
        let linear = select_jointly_solvable_routes_linear_reference(
            Vec::new(),
            candidates.clone(),
            &linear_oracle,
        )
        .await
        .expect("fixture baseline is satisfiable");
        let linear_elapsed = linear_started.elapsed();

        let bisect_started = std::time::Instant::now();
        let bisect = select_jointly_solvable_routes_bisect_for_test(
            Vec::new(),
            candidates,
            &bisect_oracle,
            4,
        )
        .await
        .expect("fixture baseline is satisfiable");
        let bisect_elapsed = bisect_started.elapsed();

        let before = linear_calls.load(Ordering::SeqCst);
        let after = bisect_calls.load(Ordering::SeqCst);
        eprintln!(
            "64-dep/2-culprit fixture: linear probes={before} wall_ms={}; \
             bisect probes={after} wall_ms={}",
            linear_elapsed.as_millis(),
            bisect_elapsed.as_millis(),
        );
        assert_eq!(before, 131, "legacy fixture count must remain pinned");
        assert!(
            after <= 40,
            "bisection must stay O(log N * culprits + residual): {after} probes",
        );
        assert_eq!(bisect, linear);
        assert_eq!(
            route_selection_bytes(&bisect),
            route_selection_bytes(&linear),
        );
    }

    #[tokio::test]
    async fn rule2_generic_probe_pool_parallelism_is_bounded_and_matches_linear() {
        let candidates = (0..12)
            .map(|index| {
                let name = format!("dense-core-{index:02}");
                emitted_route(&name, &name, "==1")
            })
            .collect::<Vec<_>>();
        let required = candidates
            .iter()
            .map(|route| route.conda_name.as_spec().to_string())
            .collect::<BTreeSet<_>>();
        let linear_oracle = {
            let required = required.clone();
            move |routes: Vec<CondaRouteSpec>| {
                let required = required.clone();
                async move {
                    let names = routes
                        .iter()
                        .map(|route| route.conda_name.as_spec().to_string())
                        .collect::<BTreeSet<_>>();
                    if required.is_subset(&names) {
                        CoInstallVerdict::Unsat(vec!["dense fixture conflict".to_string()])
                    } else {
                        CoInstallVerdict::Sat
                    }
                }
            }
        };
        let linear = select_jointly_solvable_routes_linear_reference(
            Vec::new(),
            candidates.clone(),
            &linear_oracle,
        )
        .await
        .expect("fixture baseline is satisfiable");

        // (in_flight, max_in_flight, generic_probe_calls)
        let gauge = Arc::new(Mutex::new((0usize, 0usize, 0usize)));
        let oracle = {
            let gauge = Arc::clone(&gauge);
            let required = required.clone();
            move |routes: Vec<CondaRouteSpec>| {
                let gauge = Arc::clone(&gauge);
                let required = required.clone();
                Box::pin(async move {
                    let names = routes
                        .iter()
                        .map(|route| route.conda_name.as_spec().to_string())
                        .collect::<BTreeSet<_>>();
                    if required.is_subset(&names) {
                        return CoInstallVerdict::Unsat(vec!["dense fixture conflict".to_string()]);
                    }
                    if routes.is_empty() {
                        return CoInstallVerdict::Sat;
                    }
                    {
                        let mut gauge = gauge.lock().unwrap();
                        gauge.0 += 1;
                        gauge.1 = gauge.1.max(gauge.0);
                        gauge.2 += 1;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    gauge.lock().unwrap().0 -= 1;
                    CoInstallVerdict::Sat
                }) as futures::future::BoxFuture<'static, CoInstallVerdict>
            }
        };

        let selection =
            select_jointly_solvable_routes_bisect_for_test(Vec::new(), candidates, &oracle, 3)
                .await
                .expect("fixture baseline is satisfiable");

        assert!(selection.accepted.is_empty());
        assert_eq!(selection.rejected.len(), 12);
        assert_eq!(selection, linear);
        assert_eq!(
            route_selection_bytes(&selection),
            route_selection_bytes(&linear),
        );
        let (_, max_in_flight, generic_probe_calls) = *gauge.lock().unwrap();
        assert!(generic_probe_calls > 3);
        assert_eq!(
            max_in_flight, 3,
            "generic no-hint solves must overlap without exceeding width K",
        );
    }

    #[tokio::test]
    async fn rule2_joint_solve_keeps_individually_valid_conflicting_route_on_pypi() {
        let sibling = emitted_route("sibling-runtime", "sibling-runtime", ">=4,<5");
        let candidate = emitted_route("candidate-addon", "candidate-addon", "==2.1");
        let co_solve = |routes: Vec<CondaRouteSpec>| async move {
            let names: BTreeSet<String> = routes
                .into_iter()
                .map(|route| route.conda_name.as_spec().to_string())
                .collect();
            if names.contains("sibling-runtime") && names.contains("candidate-addon") {
                CoInstallVerdict::Unsat(vec!["incompatible transitive constraints".to_string()])
            } else {
                CoInstallVerdict::Sat
            }
        };

        assert_eq!(
            co_solve(vec![candidate.clone()]).await,
            CoInstallVerdict::Sat,
            "the candidate is individually satisfiable"
        );
        let selection = select_jointly_solvable_routes(
            vec![sibling],
            vec![candidate.clone(), candidate.clone()],
            &co_solve,
        )
        .await
        .expect("the fixed conda baseline is satisfiable");

        assert!(selection.accepted.is_empty());
        assert_eq!(selection.rejected, vec![candidate]);
    }

    #[tokio::test]
    async fn rule2_joint_solve_unroutes_conflicting_group_to_pypi() {
        let left = emitted_route("worker-left", "worker-left", "==1");
        let right = emitted_route("worker-right", "worker-right", "==1");
        let unrelated = emitted_route("utility", "utility", ">=7");
        let co_solve = |routes: Vec<CondaRouteSpec>| async move {
            let names: BTreeSet<String> = routes
                .into_iter()
                .map(|route| route.conda_name.as_spec().to_string())
                .collect();
            if names.contains("worker-left") && names.contains("worker-right") {
                CoInstallVerdict::Unsat(vec!["incompatible transitive constraints".to_string()])
            } else {
                CoInstallVerdict::Sat
            }
        };

        let selection = select_jointly_solvable_routes(
            Vec::new(),
            vec![right.clone(), unrelated.clone(), left.clone()],
            &co_solve,
        )
        .await
        .expect("the fixed conda baseline is satisfiable");

        assert_eq!(selection.accepted, vec![unrelated]);
        assert_eq!(selection.rejected, vec![left, right]);
    }

    #[tokio::test]
    async fn rule2_joint_solve_uses_unsat_hint_for_singleton_core() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = AtomicUsize::new(0);
        let broken = emitted_route("zz-broken", "zz-broken", "==1");
        let mut candidates = (0..96)
            .map(|index| {
                let name = format!("candidate-{index:03}");
                emitted_route(&name, &name, "==1")
            })
            .collect::<Vec<_>>();
        candidates.push(broken.clone());
        let expected_accepted = candidates.len() - 1;
        let co_solve = |routes: Vec<CondaRouteSpec>| {
            calls.fetch_add(1, Ordering::SeqCst);
            let has_broken = routes
                .iter()
                .any(|route| route.conda_name.as_spec() == "zz-broken");
            async move {
                if has_broken {
                    CoInstallVerdict::Unsat(vec![
                        "zz-broken ==1 conflicts with the fixed runtime".to_string(),
                    ])
                } else {
                    CoInstallVerdict::Sat
                }
            }
        };

        let selection = select_jointly_solvable_routes(Vec::new(), candidates, &co_solve)
            .await
            .expect("the fixed conda baseline is satisfiable");

        assert_eq!(selection.accepted.len(), expected_accepted);
        assert_eq!(selection.rejected, vec![broken]);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "one full solve, one baseline proof, one singleton proof, and one final solve"
        );
    }

    #[tokio::test]
    async fn rule2_joint_solve_keeps_cosolvable_route_on_conda() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = AtomicUsize::new(0);
        let fixed = emitted_route("runtime", "runtime", "*");
        let candidate = emitted_route("extension", "extension", ">=2,<3");
        let co_solve = |routes: Vec<CondaRouteSpec>| {
            calls.fetch_add(1, Ordering::SeqCst);
            async move {
                assert_eq!(
                    routes
                        .iter()
                        .map(CondaRouteSpec::match_spec)
                        .map(|spec| spec.as_str().to_string())
                        .collect::<Vec<_>>(),
                    vec!["extension >=2,<3", "runtime"]
                );
                CoInstallVerdict::Sat
            }
        };

        let selection = select_jointly_solvable_routes(
            vec![fixed],
            vec![candidate.clone(), candidate.clone()],
            &co_solve,
        )
        .await
        .expect("the complete route set co-solves");

        assert_eq!(selection.accepted, vec![candidate]);
        assert!(selection.rejected.is_empty());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "happy path is one batch solve"
        );
    }

    /// The blocker-class fixture: BOTH numpy and typing-extensions have
    /// conda hits at the resolved version, but conda-forge cannot
    /// co-install the two exact pins (the unsat report names
    /// typing-extensions). The self-heal must un-route
    /// typing-extensions (wheel regained), keep numpy routed, and reach
    /// a deterministic fixpoint.
    #[tokio::test]
    async fn unroute_heals_conflicting_exact_pins() {
        let mut hits = BTreeMap::new();
        hits.insert(
            "numpy".to_string(),
            RouteProbeHit {
                conda_version: "2.1.0".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        );
        hits.insert(
            "typing-extensions".to_string(),
            RouteProbeHit {
                conda_version: "4.12.2".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        );
        let co_solve = canned_co_solve(vec![(
            BTreeSet::from(["numpy".to_string(), "typing-extensions".to_string()]),
            vec![
                "package numpy-2.1.0-py312_0 requires typing-extensions >=4.13, \
                 but typing_extensions-4.12.2-pyhd8ed1ab_0 is pinned"
                    .to_string(),
            ],
        )]);
        let mut results = Vec::new();
        for _ in 0..2 {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let closure = auto_route_fixpoint_checked(
                &auto_route_req(),
                &auto_route_opts(),
                canned_solve(Arc::clone(&calls)),
                canned_probe(hits.clone()),
                &co_solve,
            )
            .await
            .unwrap();
            // Both were named in the report; both are candidates for
            // un-routing — but numpy alone is Sat, so after
            // typing-extensions AND numpy leave round 1's candidate set,
            // the re-plan routes whatever survives. The report names
            // BOTH names, so both get blocked: closure keeps both wheels.
            let mut routed: Vec<String> = closure
                .auto_routed
                .iter()
                .map(|r| r.pypi_name.clone())
                .collect();
            routed.sort();
            let mut wheels: Vec<String> = closure.wheels.iter().map(|w| w.name.clone()).collect();
            wheels.sort();
            results.push((routed, wheels));
        }
        // Deterministic across runs.
        assert_eq!(results[0], results[1]);
        let (routed, wheels) = &results[0];
        // typing-extensions was named -> un-routed, wheel regained.
        assert!(!routed.contains(&"typing-extensions".to_string()));
        assert!(wheels.contains(&"typing-extensions".to_string()));
        // numpy was ALSO named in the report -> conservatively un-routed.
        assert!(!routed.contains(&"numpy".to_string()));
        assert!(wheels.contains(&"numpy".to_string()));
        // Protected root untouched.
        assert!(wheels.contains(&"mujoco".to_string()));
    }

    /// Only the package(s) the unsat report names get un-routed; a
    /// routed package the report does NOT name stays on the conda side.
    #[tokio::test]
    async fn unroute_is_scoped_to_named_packages() {
        let mut hits = BTreeMap::new();
        hits.insert(
            "numpy".to_string(),
            RouteProbeHit {
                conda_version: "2.1.0".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        );
        hits.insert(
            "typing-extensions".to_string(),
            RouteProbeHit {
                conda_version: "4.12.2".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        );
        // The report only names typing-extensions.
        let co_solve = canned_co_solve(vec![(
            BTreeSet::from(["typing-extensions".to_string()]),
            vec!["typing_extensions-4.12.2-pyhd8ed1ab_0 conflicts with __glibc".to_string()],
        )]);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let closure = auto_route_fixpoint_checked(
            &auto_route_req(),
            &auto_route_opts(),
            canned_solve(Arc::clone(&calls)),
            canned_probe(hits),
            co_solve,
        )
        .await
        .unwrap();
        let routed: Vec<&str> = closure
            .auto_routed
            .iter()
            .map(|r| r.pypi_name.as_str())
            .collect();
        assert_eq!(routed, vec!["numpy"], "numpy stays routed");
        assert!(
            closure.wheels.iter().any(|w| w.name == "typing-extensions"),
            "typing-extensions regains its wheel"
        );
        assert!(!closure.wheels.iter().any(|w| w.name == "numpy"));
        // The re-lock after the accepted numpy-only round saw numpy's
        // exclusion + pin but NOT typing-extensions'.
        let calls = calls.lock().unwrap();
        let last = calls.last().unwrap();
        assert!(last.no_emit_packages.contains(&"numpy".to_string()));
        assert!(
            !last
                .no_emit_packages
                .contains(&"typing-extensions".to_string())
        );
    }

    /// Mock solve for the workspace-harmonization tests: a closure with a
    /// protected root (mujoco) plus torch, whose version follows a
    /// `torch==X` constraint when present (mirrors a real uv re-lock
    /// honoring `constraint-dependencies`) and floats to 2.10.0
    /// otherwise. `fail_on` simulates "no wheel at the harmonized
    /// version" (uv lock failure) for that constraint line.
    fn harmonize_mock_solve(
        calls: Arc<Mutex<Vec<UvClosureRequest>>>,
        fail_on: Option<String>,
    ) -> impl FnMut(UvClosureRequest) -> futures::future::BoxFuture<'static, Result<UvClosure>>
    {
        move |r: UvClosureRequest| {
            let calls = Arc::clone(&calls);
            let fail_on = fail_on.clone();
            Box::pin(async move {
                calls.lock().unwrap().push(r.clone());
                if let Some(bad) = &fail_on
                    && r.constraints.constraints.iter().any(|c| c == bad)
                {
                    anyhow::bail!("uv lock: no wheels satisfy {bad}");
                }
                let torch_version = r
                    .constraints
                    .constraints
                    .iter()
                    .find_map(|c| c.strip_prefix("torch==").map(str::to_string))
                    .unwrap_or_else(|| "2.10.0".to_string());
                let excluded: BTreeSet<String> = r
                    .no_emit_packages
                    .iter()
                    .map(|n| canonical_conda_name(n))
                    .collect();
                let mk = |name: &str, version: &str| LockWheel {
                    name: name.to_string(),
                    version: version.to_string(),
                    origin: Origin::Index,
                    filename: format!("{name}-{version}-py3-none-any.whl"),
                    url: Some("https://example.com/x.whl".into()),
                    sha256: Some("00".repeat(32)),
                    requires_dist: vec![],
                    must_ship: false,
                    upstream_url: None,
                    git_source: None,
                    sdist_source: None,
                };
                let mut wheels = vec![mk("mujoco", "3.5.0")];
                if !excluded.contains("torch") {
                    wheels.push(mk("torch", &torch_version));
                }
                let pins = wheels
                    .iter()
                    .map(|w| (w.name.clone(), w.version.clone()))
                    .collect();
                Ok(UvClosure {
                    wheels,
                    pins,
                    uv_version: "0.11.15".into(),
                    auto_routed: vec![],
                    auto_dropped: BTreeSet::new(),
                    effective_input_requirements: None,
                    dependency_graph: UvDependencyGraph::default(),
                })
            })
        }
    }

    /// Echo probe: a hit for conda `pytorch` at exactly the requested
    /// spec version (`==X` -> X), mirroring a channel that has every
    /// version. Other names miss.
    fn harmonize_mock_probe()
    -> impl Fn(String, String) -> futures::future::BoxFuture<'static, Option<RouteProbeHit>> {
        |conda_name: String, spec: String| {
            Box::pin(async move {
                if conda_name != "pytorch" {
                    return None;
                }
                let version = spec.trim_start_matches('=').to_string();
                Some(RouteProbeHit {
                    conda_version: version,
                    channel: "c/linux-64".into(),
                    depends: Vec::new(),
                })
            })
        }
    }

    fn harmonize_opts() -> AutoRouteOptions {
        AutoRouteOptions {
            enabled: true,
            keep_pypi: BTreeSet::new(),
            force_conda: BTreeSet::new(),
            protected: BTreeSet::from(["mujoco".to_string()]),
            name_map: mapped_name_map(&[("torch", "pytorch")]),
            abi_anchor_pins: BTreeMap::new(),
            workspace_conda_versions: BTreeMap::from([(
                "pytorch".to_string(),
                "2.7.0".to_string(),
            )]),
            ..Default::default()
        }
    }

    /// Version-aware co-solve: unsat naming pytorch while the candidate
    /// set carries pytorch at 2.10.0 (the run-34 clash against the
    /// hand-written pytorch-gpu ==2.7.0); Sat at 2.7.0.
    fn harmonize_mock_co_solve()
    -> impl Fn(Vec<AutoRoutedPackage>) -> futures::future::BoxFuture<'static, CoInstallVerdict>
    {
        |candidate: Vec<AutoRoutedPackage>| {
            let bad = candidate
                .iter()
                .any(|r| r.conda_name == "pytorch" && r.conda_version == "2.10.0");
            Box::pin(async move {
                if bad {
                    CoInstallVerdict::Unsat(vec![
                        "nothing provides pytorch 2.7.0 cuda* needed by                          pytorch-gpu-2.7.0, but pytorch ==2.10.0 is pinned"
                            .to_string(),
                    ])
                } else {
                    CoInstallVerdict::Sat
                }
            })
        }
    }

    /// A routed package named by the co-install unsat whose exact conda name
    /// has a precise, directly-owned workspace fact at another version is
    /// HARMONIZED -- pypi is re-pinned and re-routed -- rather than un-routed
    /// into a wheel that would clobber the workspace's conda package.
    #[tokio::test]
    async fn workspace_harmonize_repins_named_route_instead_of_unroute() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let closure = auto_route_fixpoint_checked(
            &auto_route_req(),
            &harmonize_opts(),
            harmonize_mock_solve(Arc::clone(&calls), None),
            harmonize_mock_probe(),
            harmonize_mock_co_solve(),
        )
        .await
        .unwrap();
        let torch = closure
            .auto_routed
            .iter()
            .find(|r| r.pypi_name == "torch")
            .expect("torch must stay ROUTED (harmonized), not un-routed");
        assert_eq!(torch.conda_name, "pytorch");
        assert_eq!(
            torch.conda_version, "2.7.0",
            "routed at the workspace's version, not uv's 2.10.0 pick"
        );
        assert!(
            !closure.wheels.iter().any(|w| w.name == "torch"),
            "no torch wheel may ship (it would clobber conda pytorch)"
        );
        // The harmonized constraint reached the re-lock.
        let calls = calls.lock().unwrap();
        assert!(
            calls.iter().any(|r| r
                .constraints
                .constraints
                .iter()
                .any(|c| c == "torch==2.7.0")),
            "harmonized uv constraint must be applied on the re-lock"
        );
    }

    /// Fallback: the harmonized version has no satisfiable pypi-side
    /// pick (uv lock fails under the `torch==2.7.0` constraint) -- the
    /// pin is dropped and torch is UN-ROUTED (pre-harmonization
    /// behavior), keeping the fixpoint alive instead of erroring out.
    #[tokio::test]
    async fn workspace_harmonize_falls_back_to_unroute_when_pypi_refuses() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let closure = auto_route_fixpoint_checked(
            &auto_route_req(),
            &harmonize_opts(),
            harmonize_mock_solve(Arc::clone(&calls), Some("torch==2.7.0".to_string())),
            harmonize_mock_probe(),
            harmonize_mock_co_solve(),
        )
        .await
        .unwrap();
        assert!(
            !closure.auto_routed.iter().any(|r| r.pypi_name == "torch"),
            "torch must be un-routed when harmonization cannot lock"
        );
        assert!(
            closure.wheels.iter().any(|w| w.name == "torch"),
            "torch ships as a wheel again (un-route fallback)"
        );
    }

    /// The cuda-bindings/cuda-version shape: the unsat report blames a
    /// shared TRANSITIVE anchor package's name, not either routed
    /// candidate's own name — `unsat_reason_names_package` finds
    /// nothing to blame directly. The greedy retry-solve fallback must
    /// still isolate and un-route the offender (removing just one of
    /// the two candidates resolves the conflict) instead of giving up.
    #[tokio::test]
    async fn unroute_greedy_fallback_heals_unnamed_transitive_conflict() {
        let mut hits = BTreeMap::new();
        hits.insert(
            "numpy".to_string(),
            RouteProbeHit {
                conda_version: "2.1.0".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        );
        hits.insert(
            "typing-extensions".to_string(),
            RouteProbeHit {
                conda_version: "4.12.2".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        );
        // Custom co_solve (not `canned_co_solve`, which keys unsat off a
        // conflict SET): Unsat only when BOTH are present, and the
        // reason names neither routed package — only a transitive
        // anchor ("cuda-version") that isn't itself a routed candidate.
        let co_solve = |candidate: Vec<AutoRoutedPackage>| {
            let names: BTreeSet<String> = candidate.iter().map(|r| r.conda_name.clone()).collect();
            let verdict = if names.contains("numpy") && names.contains("typing-extensions") {
                CoInstallVerdict::Unsat(vec![
                    "cuda-version >=13,<14.0a0, for which no candidates were found".to_string(),
                ])
            } else {
                CoInstallVerdict::Sat
            };
            Box::pin(async move { verdict })
                as futures::future::BoxFuture<'static, CoInstallVerdict>
        };
        let calls = Arc::new(Mutex::new(Vec::new()));
        let closure = auto_route_fixpoint_checked(
            &auto_route_req(),
            &auto_route_opts(),
            canned_solve(Arc::clone(&calls)),
            canned_probe(hits),
            co_solve,
        )
        .await
        .unwrap();
        let routed: Vec<String> = closure
            .auto_routed
            .iter()
            .map(|r| r.pypi_name.clone())
            .collect();
        // Exactly one of the two got un-routed (whichever the greedy
        // scan tried first) -- the conflict is healed, not left unsat
        // nor over-pruned to both.
        assert_eq!(routed.len(), 1, "routed: {routed:?}");
        // mujoco (protected root) plus whichever of numpy/typing-extensions
        // was NOT un-routed.
        assert_eq!(
            closure.wheels.len() + routed.len(),
            3,
            "wheels+routed: {:?} {:?}",
            closure.wheels.iter().map(|w| &w.name).collect::<Vec<_>>(),
            routed
        );
    }

    /// A previously ACCEPTED route that a later round's cumulative check
    /// implicates gets reverted: request rebuilt without its pin, wheel
    /// regained.
    #[tokio::test]
    async fn unroute_reverts_previously_accepted_route() {
        // Stateful probe: typing-extensions' hit only appears on its
        // SECOND probe (fresh repodata mid-loop), so numpy routes alone
        // in round 1 and typing-extensions joins in round 2.
        let te_probes = Arc::new(Mutex::new(0usize));
        let probe = {
            let te_probes = Arc::clone(&te_probes);
            move |name: String, _spec: String| {
                let hit = match name.as_str() {
                    "numpy" => Some(RouteProbeHit {
                        conda_version: "2.1.0".into(),
                        channel: "c/linux-64".into(),
                        depends: Vec::new(),
                    }),
                    "typing-extensions" => {
                        let mut n = te_probes.lock().unwrap();
                        *n += 1;
                        (*n >= 2).then(|| RouteProbeHit {
                            conda_version: "4.12.2".into(),
                            channel: "c/linux-64".into(),
                            depends: Vec::new(),
                        })
                    }
                    _ => None,
                };
                Box::pin(async move { hit })
                    as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
            }
        };
        // numpy alone: Sat. numpy + typing-extensions: Unsat naming
        // numpy (the earlier-accepted route is the conflicting one).
        let co_solve = canned_co_solve(vec![(
            BTreeSet::from(["numpy".to_string(), "typing-extensions".to_string()]),
            vec!["package numpy-2.1.0-py312_0 requires typing-extensions >=4.13".to_string()],
        )]);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let closure = auto_route_fixpoint_checked(
            &auto_route_req(),
            &auto_route_opts(),
            canned_solve(Arc::clone(&calls)),
            probe,
            co_solve,
        )
        .await
        .unwrap();
        // Report named both -> numpy (accepted in round 1) reverted,
        // typing-extensions blocked; nothing stays routed.
        assert!(
            !closure.auto_routed.iter().any(|r| r.pypi_name == "numpy"),
            "numpy's earlier route must be reverted; got {:?}",
            closure.auto_routed
        );
        assert!(closure.wheels.iter().any(|w| w.name == "numpy"));
        assert!(closure.wheels.iter().any(|w| w.name == "typing-extensions"));
        // The final request no longer carries numpy's exclusion/pin.
        let calls = calls.lock().unwrap();
        let last = calls.last().unwrap();
        assert!(!last.no_emit_packages.contains(&"numpy".to_string()));
        assert!(
            !last
                .constraints
                .constraints
                .iter()
                .any(|c| c.starts_with("numpy=="))
        );
    }

    /// `force-conda` names are exempt from the self-heal: they stay
    /// routed even when the unsat report names them.
    #[tokio::test]
    async fn force_conda_names_survive_unsat_reports() {
        let mut hits = BTreeMap::new();
        hits.insert(
            "numpy".to_string(),
            RouteProbeHit {
                conda_version: "2.1.0".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        );
        let co_solve = canned_co_solve(vec![(
            BTreeSet::from(["numpy".to_string()]),
            vec!["numpy ==2.1.0 conflicts with the channel matrix".to_string()],
        )]);
        let mut opts = auto_route_opts();
        opts.force_conda.insert("numpy".to_string());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let closure = auto_route_fixpoint_checked(
            &auto_route_req(),
            &opts,
            canned_solve(Arc::clone(&calls)),
            canned_probe(hits),
            co_solve,
        )
        .await
        .unwrap();
        assert_eq!(closure.auto_routed.len(), 1);
        assert_eq!(closure.auto_routed[0].pypi_name, "numpy");
        assert!(!closure.wheels.iter().any(|w| w.name == "numpy"));
    }

    /// An unsat report that names NO routed package (channel-side
    /// breakage, independent of ANY routed candidate — e.g. python
    /// itself has no viable build on this channel) cannot be healed by
    /// un-routing: neither the name-match path nor the greedy
    /// retry-solve fallback finds a single-candidate fix (the empty
    /// conflict set below matches every candidate set, including the
    /// empty one, modeling a conflict genuinely unrelated to what's
    /// routed), so the round applies unchanged with a warning.
    #[tokio::test]
    async fn unsat_naming_no_routed_package_applies_round() {
        let mut hits = BTreeMap::new();
        hits.insert(
            "numpy".to_string(),
            RouteProbeHit {
                conda_version: "2.1.0".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        );
        let co_solve = canned_co_solve(vec![(
            BTreeSet::new(),
            vec!["python 3.12.* cannot be installed: no candidates".to_string()],
        )]);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let closure = auto_route_fixpoint_checked(
            &auto_route_req(),
            &auto_route_opts(),
            canned_solve(Arc::clone(&calls)),
            canned_probe(hits),
            co_solve,
        )
        .await
        .unwrap();
        assert_eq!(closure.auto_routed.len(), 1);
        assert_eq!(closure.auto_routed[0].pypi_name, "numpy");
    }

    /// A solver-proven failure of the fixed workspace baseline cannot be
    /// healed by removing auto-routes. Keep the emitted route set exactly as
    /// before, but do not spend one solve per candidate subset proving it.
    #[tokio::test]
    async fn unsat_fixed_baseline_skips_greedy_candidate_subsets() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut hits = BTreeMap::new();
        for (name, version) in [("numpy", "2.1.0"), ("typing-extensions", "4.12.2")] {
            hits.insert(
                name.to_string(),
                RouteProbeHit {
                    conda_version: version.into(),
                    channel: "c/linux-64".into(),
                    depends: Vec::new(),
                },
            );
        }
        let co_solve_calls = Arc::new(AtomicUsize::new(0));
        let co_solve = {
            let co_solve_calls = Arc::clone(&co_solve_calls);
            move |_candidate: Vec<AutoRoutedPackage>| {
                co_solve_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    CoInstallVerdict::Unsat(vec![
                        "cuda-toolkit requires __win, for which no candidates were found".into(),
                    ])
                }) as futures::future::BoxFuture<'static, CoInstallVerdict>
            }
        };
        let calls = Arc::new(Mutex::new(Vec::new()));
        let closure = auto_route_fixpoint_checked(
            &auto_route_req(),
            &auto_route_opts(),
            canned_solve(Arc::clone(&calls)),
            canned_probe(hits),
            co_solve,
        )
        .await
        .unwrap();

        assert_eq!(
            closure.auto_routed.len(),
            2,
            "the fixed-baseline failure must preserve the legacy accepted routes"
        );
        assert_eq!(
            co_solve_calls.load(Ordering::SeqCst),
            2,
            "one candidate check plus one fixed-baseline proof; no greedy subsets"
        );
    }

    // ---- self-heal: structured two-pass detection ------------------------

    /// Concrete "no builder" type for tests that disable the build rung
    /// (`sdist-build = "never"`) — `None::<NoBuild>` is the terse
    /// turbofish-free spelling.
    type NoBuild =
        fn(String, Option<String>) -> futures::future::BoxFuture<'static, Result<BuiltSdistWheel>>;

    fn sdist_source_fixture(name: &str, version: &str) -> Option<crate::lock::SdistWheelSource> {
        Some(crate::lock::SdistWheelSource {
            index: "https://pypi.org/simple/".to_string(),
            name: name.to_string(),
            version: version.to_string(),
            sdist_url: format!(
                "https://files.pythonhosted.org/packages/{name}-{version}.tar.gz#sha256=deadbeef"
            ),
        })
    }

    /// Build a [`HealNeeded`] the way `compute_closure`'s two-pass would.
    fn heal_needed(
        sdist_only: &[(&str, &str)],
        prerelease: &[(&str, &str)],
        original_error: &str,
    ) -> anyhow::Error {
        anyhow::Error::new(HealNeeded {
            sdist_only: sdist_only
                .iter()
                .map(|(n, v)| (n.to_string(), v.to_string()))
                .collect(),
            prerelease: prerelease
                .iter()
                .map(|(n, v)| (n.to_string(), v.to_string()))
                .collect(),
            original_error: original_error.to_string(),
        })
    }

    // ---- offender classification (structured, no prose parsing) ----------

    #[test]
    fn classify_pylock_offenders_splits_sdist_only_and_prerelease() {
        // A Pass-B export with four packages: a plain index wheel (not an
        // offender), an sdist-only package (source dist + no wheels), a
        // pre-release-versioned wheel, and a local/directory source (never
        // an offender).
        let pylock = r#"
lock-version = "1.0"
created-by = "uv"

[[packages]]
name = "requests"
version = "2.32.0"
[[packages.wheels]]
name = "requests-2.32.0-py3-none-any.whl"
url = "https://files.pythonhosted.org/requests-2.32.0-py3-none-any.whl"
[packages.wheels.hashes]
sha256 = "1111111111111111111111111111111111111111111111111111111111111111"

[[packages]]
name = "pyperclip"
version = "1.8.2"
[packages.sdist]
name = "pyperclip-1.8.2.tar.gz"
url = "https://files.pythonhosted.org/pyperclip-1.8.2.tar.gz"
[packages.sdist.hashes]
sha256 = "2222222222222222222222222222222222222222222222222222222222222222"

[[packages]]
name = "tinyobjloader"
version = "2.0.0rc13"
[[packages.wheels]]
name = "tinyobjloader-2.0.0rc13-cp312-cp312-manylinux_2_28_x86_64.whl"
url = "https://files.pythonhosted.org/tinyobjloader-2.0.0rc13.whl"
[packages.wheels.hashes]
sha256 = "3333333333333333333333333333333333333333333333333333333333333333"

[[packages]]
name = "my-editable"
version = "0.1.0"
[packages.directory]
path = "../my-editable"
"#;
        let offenders = classify_pylock_offenders(pylock).unwrap();
        assert_eq!(
            offenders.sdist_only,
            vec![("pyperclip".to_string(), "1.8.2".to_string())],
            "only the source-dist-without-wheels package is sdist-only"
        );
        assert_eq!(
            offenders.prerelease,
            vec![("tinyobjloader".to_string(), "2.0.0rc13".to_string())],
            "only the PEP 440 pre-release version is a prerelease offender"
        );
    }

    #[test]
    fn classify_pylock_offenders_flags_wheelless_prerelease_in_both() {
        // A package that is BOTH sdist-only AND a pre-release lands in
        // both lists (each rung handles its own concern).
        let pylock = r#"
lock-version = "1.0"
created-by = "uv"

[[packages]]
name = "weird"
version = "0.9.0a1"
[packages.sdist]
name = "weird-0.9.0a1.tar.gz"
url = "https://example/weird-0.9.0a1.tar.gz"
[packages.sdist.hashes]
sha256 = "4444444444444444444444444444444444444444444444444444444444444444"
"#;
        let offenders = classify_pylock_offenders(pylock).unwrap();
        assert_eq!(
            offenders.sdist_only,
            vec![("weird".to_string(), "0.9.0a1".to_string())]
        );
        assert_eq!(
            offenders.prerelease,
            vec![("weird".to_string(), "0.9.0a1".to_string())]
        );
    }

    // ---- Pass A / Pass B lock-arg invariant ------------------------------

    /// Multiset of the tokens in `a` not balanced by `b` and vice versa.
    fn arg_symmetric_difference(a: &[String], b: &[String]) -> BTreeSet<String> {
        let mut counts: BTreeMap<String, i64> = BTreeMap::new();
        for t in a {
            *counts.entry(t.clone()).or_default() += 1;
        }
        for t in b {
            *counts.entry(t.clone()).or_default() -= 1;
        }
        counts
            .into_iter()
            .filter(|(_, c)| *c != 0)
            .map(|(t, _)| t)
            .collect()
    }

    /// Drift guard (the coordinator's whack-a-mole close-out): Pass A and
    /// Pass B lock-arg vectors are single-sourced through `build_lock_args`
    /// and may differ ONLY by the known relaxations. Any NEW restrictive
    /// flag added to the shared builder appears in BOTH passes
    /// automatically; a flag added to only one pass (via a new relaxation
    /// field) shows up in the symmetric difference and fails this test
    /// unless deliberately classified here.
    #[test]
    fn pass_a_and_pass_b_differ_only_by_known_relaxations() {
        let dir = Path::new("/tmp/proj");
        let indexes = vec![
            "https://pypi.nvidia.com".to_string(),
            "https://pypi.org/simple/".to_string(),
        ];
        let a = build_lock_args(dir, "3.12", &indexes, None, false, LockRelaxations::PASS_A);
        let b_auto = build_lock_args(
            dir,
            "3.12",
            &indexes,
            None,
            false,
            LockRelaxations::PASS_B_AUTO,
        );
        let b_never = build_lock_args(
            dir,
            "3.12",
            &indexes,
            None,
            false,
            LockRelaxations::PASS_B_NEVER,
        );

        // Pass A vs Pass B (auto): drop `--no-build`, flip prerelease value.
        assert_eq!(
            arg_symmetric_difference(&a, &b_auto),
            BTreeSet::from([
                "--no-build".to_string(),
                "if-necessary-or-explicit".to_string(),
                "allow".to_string(),
            ]),
            "Pass A/B(auto) may differ ONLY by the no-build gate + prerelease value; \
             a new deny-style flag added to only one pass would surface here"
        );
        // Pass A vs Pass B (never): prerelease value only (`--no-build`
        // stays -- build policy is orthogonal to prerelease healing).
        assert_eq!(
            arg_symmetric_difference(&a, &b_never),
            BTreeSet::from(["if-necessary-or-explicit".to_string(), "allow".to_string(),]),
            "under `sdist-build = never`, Pass B keeps --no-build and relaxes only prerelease"
        );
        // `--no-build` really is retained under Never and dropped under Auto.
        assert!(b_never.iter().any(|t| t == "--no-build"));
        assert!(!b_auto.iter().any(|t| t == "--no-build"));
    }

    #[test]
    fn pass_a_lock_args_carry_prerelease_policy() {
        // Regression: the CLI args vector must carry the prerelease policy
        // (UV_NO_CONFIG=1 strips it from the synthesized pyproject table).
        let dir = Path::new("/tmp/proj");
        let a = build_lock_args(
            dir,
            "cpython@3.12",
            &[],
            None,
            false,
            LockRelaxations::PASS_A,
        );
        let idx = a
            .iter()
            .position(|t| t == "--prerelease")
            .expect("--prerelease flag present");
        assert_eq!(
            a.get(idx + 1).map(String::as_str),
            Some("if-necessary-or-explicit")
        );
        let python_idx = a.iter().position(|token| token == "--python").unwrap();
        assert_eq!(
            a.get(python_idx + 1).map(String::as_str),
            Some("cpython@3.12")
        );
    }

    #[test]
    fn foreign_pass_b_retains_no_build() {
        let foreign = LockRelaxations::pass_b_for(crate::config::SdistBuildPolicy::Auto, false);
        assert_eq!(foreign, LockRelaxations::PASS_B_NEVER);
        let args = build_lock_args(
            Path::new("/tmp/project"),
            "cpython@3.11",
            &[],
            None,
            false,
            foreign,
        );
        assert!(args.iter().any(|token| token == "--no-build"));
    }

    // ---- heal ladder driven by the structured verdict --------------------

    /// A non-[`HealNeeded`] error (e.g. a genuine conflict or the
    /// platform-tag ceiling `compute_closure` refuses to two-pass) passes
    /// straight through the heal wrapper: no retry, no probe, no build.
    #[tokio::test]
    async fn heal_passes_through_non_healneeded_errors() {
        let calls = Arc::new(Mutex::new(0usize));
        let solve = {
            let calls = Arc::clone(&calls);
            move |_r: UvClosureRequest| {
                let calls = Arc::clone(&calls);
                Box::pin(async move {
                    *calls.lock().unwrap() += 1;
                    bail!("uv lock failed ... has no wheels with a matching platform tag ...")
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let probe_calls = Arc::new(Mutex::new(0usize));
        let sdist_probe = {
            let probe_calls = Arc::clone(&probe_calls);
            move |_n: String, _s: String| {
                let probe_calls = Arc::clone(&probe_calls);
                Box::pin(async move {
                    *probe_calls.lock().unwrap() += 1;
                    None
                }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
            }
        };
        let err = auto_route_fixpoint_with_sdist_heal(
            &auto_route_req(),
            &auto_route_opts(),
            solve,
            probe,
            sdist_probe,
            None::<NoBuild>,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("platform tag"), "{err}");
        assert_eq!(
            *calls.lock().unwrap(),
            1,
            "no retry on a non-HealNeeded error"
        );
        assert_eq!(
            *probe_calls.lock().unwrap(),
            0,
            "no probe on a non-HealNeeded error"
        );
    }

    /// Sdist-only offender: the mock `compute_closure` reports it as a
    /// structured [`HealNeeded`] until a wheel source exists, at which
    /// point the re-solve succeeds. The conda-route rung hits AND the
    /// build rung runs in the SAME round (routing alone can never satisfy
    /// `uv lock`).
    #[tokio::test]
    async fn heal_routes_and_builds_sdist_only_offender() {
        let attempts = Arc::new(Mutex::new(0usize));
        let solve = {
            let attempts = Arc::clone(&attempts);
            move |r: UvClosureRequest| {
                let attempts = Arc::clone(&attempts);
                Box::pin(async move {
                    *attempts.lock().unwrap() += 1;
                    // Model the real resolver: a path source alone is NOT
                    // enough for a transitive dep -- the name must ALSO be
                    // pinned first-party (isaac-pack idna-ssl regression).
                    if !r.built_wheel_sources.contains_key("pyperclip")
                        || r.explicit_pins.get("pyperclip").map(String::as_str) != Some("1.8.2")
                    {
                        return Err(heal_needed(
                            &[("pyperclip", "1.8.2")],
                            &[],
                            "package `pyperclip` has no usable wheels",
                        ));
                    }
                    parse_pylock_closure(
                        PYLOCK_FIXTURE,
                        &target("3.12", "linux-64"),
                        &BTreeSet::new(),
                        "0.11.15",
                    )
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let seen_specs = Arc::new(Mutex::new(Vec::new()));
        let sdist_probe = {
            let seen_specs = Arc::clone(&seen_specs);
            move |name: String, spec: String| {
                let seen_specs = Arc::clone(&seen_specs);
                Box::pin(async move {
                    seen_specs.lock().unwrap().push(spec.clone());
                    if name == "pyperclip" {
                        Some(RouteProbeHit {
                            // Deliberately differs from the structured PyPI
                            // offender version: the two version domains must
                            // remain distinct in the persisted route fact.
                            conda_version: "1.8.3".into(),
                            channel: "https://conda.anaconda.org/conda-forge/linux-64".into(),
                            depends: Vec::new(),
                        })
                    } else {
                        None
                    }
                }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
            }
        };
        let seen_build_reqs = Arc::new(Mutex::new(Vec::new()));
        let sdist_build = {
            let seen_build_reqs = Arc::clone(&seen_build_reqs);
            move |name: String, req: Option<String>| {
                let seen_build_reqs = Arc::clone(&seen_build_reqs);
                Box::pin(async move {
                    seen_build_reqs.lock().unwrap().push(req);
                    Ok(BuiltSdistWheel {
                        pypi_name: name.clone(),
                        version: "1.8.2".to_string(),
                        filename: "pyperclip-1.8.2-py3-none-any.whl".to_string(),
                        wheel_path: PathBuf::from("/tmp/wheels/pyperclip-1.8.2-py3-none-any.whl"),
                        sha256: "a".repeat(64),
                        sdist_source: sdist_source_fixture("pyperclip", "1.8.2"),
                    })
                }) as futures::future::BoxFuture<'static, Result<BuiltSdistWheel>>
            }
        };
        let closure = auto_route_fixpoint_with_sdist_heal(
            &auto_route_req(),
            &auto_route_opts(),
            solve,
            probe,
            sdist_probe,
            Some(sdist_build),
        )
        .await
        .unwrap();
        assert_eq!(
            *attempts.lock().unwrap(),
            2,
            "one failure + one healed retry"
        );
        // Both rungs keyed on the EXACT resolved version from Pass B.
        assert_eq!(
            seen_specs.lock().unwrap().as_slice(),
            &["==1.8.2".to_string()]
        );
        assert_eq!(
            seen_build_reqs.lock().unwrap().as_slice(),
            &[Some("==1.8.2".to_string())]
        );
        assert_eq!(closure.auto_routed.len(), 1);
        assert_eq!(closure.auto_routed[0].pypi_name, "pyperclip");
        assert_eq!(closure.auto_routed[0].pypi_version, "1.8.2");
        assert_eq!(closure.auto_routed[0].conda_version, "1.8.3");
        assert_eq!(
            closure.auto_routed[0].origin,
            RouteOrigin::SdistHeal,
            "rung 1 of the sdist self-heal is a distinct route vector from the \
             fixpoint sweep and must say so in the record"
        );
        let built = closure
            .wheels
            .iter()
            .find(|w| w.name == "pyperclip")
            .expect("built wheel spliced");
        assert!(matches!(built.origin, Origin::Built));
        assert_eq!(built.version, "1.8.2");
    }

    /// An exact-pinned, sdist-only transitive is built once and injected into
    /// the retry request as both a local source and an explicit first-party pin.
    #[tokio::test]
    async fn heal_retries_once_after_building_exact_pinned_sdist_only_dep() {
        let wheel_path = PathBuf::from("/tmp/wheels/pyperclip-1.8.0-py3-none-any.whl");
        let solve_requests = Arc::new(Mutex::new(Vec::new()));
        let solve = {
            let solve_requests = Arc::clone(&solve_requests);
            let wheel_path = wheel_path.clone();
            move |r: UvClosureRequest| {
                let solve_requests = Arc::clone(&solve_requests);
                let wheel_path = wheel_path.clone();
                Box::pin(async move {
                    solve_requests.lock().unwrap().push((
                        r.built_wheel_sources.get("pyperclip").cloned(),
                        r.explicit_pins.get("pyperclip").cloned(),
                    ));
                    if r.built_wheel_sources.get("pyperclip") != Some(&wheel_path)
                        || r.explicit_pins.get("pyperclip").map(String::as_str) != Some("1.8.0")
                    {
                        return Err(heal_needed(
                            &[("pyperclip", "1.8.0")],
                            &[],
                            "package `pyperclip==1.8.0` has no usable wheels",
                        ));
                    }
                    parse_pylock_closure(
                        PYLOCK_FIXTURE,
                        &target("3.12", "linux-64"),
                        &BTreeSet::new(),
                        "0.11.15",
                    )
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let sdist_probe_calls = Arc::new(Mutex::new(Vec::new()));
        let sdist_probe = {
            let sdist_probe_calls = Arc::clone(&sdist_probe_calls);
            move |name: String, spec: String| {
                let sdist_probe_calls = Arc::clone(&sdist_probe_calls);
                Box::pin(async move {
                    sdist_probe_calls.lock().unwrap().push((name, spec));
                    None
                }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
            }
        };
        let build_calls = Arc::new(Mutex::new(Vec::new()));
        let sdist_build = {
            let build_calls = Arc::clone(&build_calls);
            let wheel_path = wheel_path.clone();
            move |name: String, requirement: Option<String>| {
                let build_calls = Arc::clone(&build_calls);
                let wheel_path = wheel_path.clone();
                Box::pin(async move {
                    build_calls
                        .lock()
                        .unwrap()
                        .push((name.clone(), requirement));
                    Ok(BuiltSdistWheel {
                        pypi_name: name,
                        version: "1.8.0".to_string(),
                        filename: "pyperclip-1.8.0-py3-none-any.whl".to_string(),
                        wheel_path,
                        sha256: "b".repeat(64),
                        sdist_source: sdist_source_fixture("pyperclip", "1.8.0"),
                    })
                }) as futures::future::BoxFuture<'static, Result<BuiltSdistWheel>>
            }
        };

        let closure = auto_route_fixpoint_with_sdist_heal(
            &auto_route_req(),
            &auto_route_opts(),
            solve,
            probe,
            sdist_probe,
            Some(sdist_build),
        )
        .await
        .expect("sdist build must heal the closure");

        assert_eq!(
            *solve_requests.lock().unwrap(),
            vec![(None, None), (Some(wheel_path), Some("1.8.0".to_string())),],
            "the second and only retry must carry the built source and exact pin",
        );
        assert_eq!(
            *sdist_probe_calls.lock().unwrap(),
            vec![("pyperclip".to_string(), "==1.8.0".to_string())],
            "the conda route is probed once and deliberately misses",
        );
        assert_eq!(
            *build_calls.lock().unwrap(),
            vec![("pyperclip".to_string(), Some("==1.8.0".to_string()),)],
            "the exact-pinned sdist must be built once",
        );
        assert!(closure.auto_routed.is_empty(), "no conda route was found");
        let built = closure
            .wheels
            .iter()
            .find(|wheel| wheel.name == "pyperclip")
            .expect("built pyperclip wheel must be spliced into the closure");
        assert!(matches!(built.origin, Origin::Built));
        assert_eq!(built.version, "1.8.0");
    }

    /// A build FAILURE surfaces the original error plus the build log tail
    /// and never silently drops the dependency.
    #[tokio::test]
    async fn heal_surfaces_build_failure_log_tail() {
        let solve = |_r: UvClosureRequest| {
            Box::pin(async {
                Err(heal_needed(
                    &[("pyperclip", "1.8.2")],
                    &[],
                    "package `pyperclip` has no usable wheels",
                ))
            }) as futures::future::BoxFuture<'static, Result<UvClosure>>
        };
        let probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let sdist_probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let sdist_build = |_n: String, _r: Option<String>| {
            Box::pin(async {
                bail!("uv [\"build\", \"--wheel\"] failed (status 1): error: missing gcc")
            }) as futures::future::BoxFuture<'static, Result<BuiltSdistWheel>>
        };
        let err = auto_route_fixpoint_with_sdist_heal(
            &auto_route_req(),
            &auto_route_opts(),
            solve,
            probe,
            sdist_probe,
            Some(sdist_build),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("has no usable wheels"), "{msg}");
        assert!(msg.contains("sdist auto-build failed"), "{msg}");
        assert!(msg.contains("missing gcc"), "{msg}");
    }

    /// F28 rung 3 (wheel retreat): Pass B drifted `mujoco` up onto
    /// 3.12.0, which publishes only a tar.gz whose build needs
    /// `MUJOCO_PATH`. The build FAILS, so the heal must cap
    /// `mujoco<3.12.0` and re-solve rather than surfacing Pass A's error;
    /// the retreat lands on the newest wheeled release (3.11.0).
    #[tokio::test]
    async fn heal_caps_and_resolves_when_sdist_build_fails() {
        let seen_constraints = Arc::new(Mutex::new(Vec::new()));
        let solve = {
            let seen_constraints = Arc::clone(&seen_constraints);
            move |r: UvClosureRequest| {
                let seen_constraints = Arc::clone(&seen_constraints);
                Box::pin(async move {
                    let constraints = r.constraints.constraints.clone();
                    seen_constraints.lock().unwrap().push(constraints.clone());
                    if constraints.iter().any(|c| c == "mujoco<3.12.0") {
                        // Capped: uv retreats to the wheeled 3.11.0.
                        parse_pylock_closure(
                            PYLOCK_FIXTURE,
                            &target("3.12", "linux-64"),
                            &BTreeSet::new(),
                            "0.11.15",
                        )
                    } else {
                        Err(heal_needed(
                            &[("mujoco", "3.12.0")],
                            &[],
                            "distribution mujoco==3.12.0 can't be installed \
                             because it has no usable wheels",
                        ))
                    }
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let sdist_probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let sdist_build = |_n: String, _r: Option<String>| {
            Box::pin(async {
                bail!(
                    "uv [\"build\", \"--wheel\"] failed (status 1)\n    RuntimeError: \
                     MUJOCO_PATH environment variable is not set"
                )
            }) as futures::future::BoxFuture<'static, Result<BuiltSdistWheel>>
        };
        auto_route_fixpoint_with_sdist_heal(
            &auto_route_req(),
            &auto_route_opts(),
            solve,
            probe,
            sdist_probe,
            Some(sdist_build),
        )
        .await
        .expect("the retreat cap must heal the closure, not surface Pass A's error");
        let seen = seen_constraints.lock().unwrap();
        assert!(
            seen.len() >= 2,
            "expected a re-solve after the cap: {seen:?}"
        );
        assert!(
            !seen[0].iter().any(|c| c == "mujoco<3.12.0"),
            "the first attempt must be uncapped: {seen:?}"
        );
        assert!(
            seen[1].iter().any(|c| c == "mujoco<3.12.0"),
            "the re-solve after the failed build must carry the cap: {seen:?}"
        );
    }

    /// N27-RETREAD-173, THE ARM THAT WOULD HAVE CAUGHT IT. The sibling above is
    /// the LEGITIMATE retreat: the sdist genuinely cannot build at that version,
    /// so capping it below and re-solving is the fix. This one is the same
    /// failing build with an ENVIRONMENTAL cause -- the hermetic toolchain could
    /// not be provisioned at all -- and it must NOT be healed, because there is
    /// no version of `mujoco` at which a store root of the wrong length becomes
    /// the right length.
    ///
    /// WHAT IT LOOKED LIKE IN PRODUCTION (COLDMEAS-1, jobs 6118942 / 6119148 /
    /// 6120388 / 6136962): a `rattler-build debug setup` that panicked on a path
    /// length was healed into `capping pyperclip<1.8.0 and re-solving` and
    /// delivered to the operator as `isaacsim-core==5.1.0.0 cannot be used ...
    /// unsatisfiable`. Four arms were filed as pack conflicts on that evidence.
    ///
    /// Two independent assertions, so a fix that only improves the WORDING is
    /// still red: the error must name the hermetic row, AND the solver must be
    /// called exactly once -- no cap, no re-solve.
    #[tokio::test]
    async fn a_hermetic_provision_failure_ends_the_heal_instead_of_capping_the_package() {
        let seen_constraints = Arc::new(Mutex::new(Vec::new()));
        let solve = {
            let seen_constraints = Arc::clone(&seen_constraints);
            move |r: UvClosureRequest| {
                let seen_constraints = Arc::clone(&seen_constraints);
                Box::pin(async move {
                    seen_constraints
                        .lock()
                        .unwrap()
                        .push(r.constraints.constraints.clone());
                    Err(heal_needed(
                        &[("mujoco", "3.12.0")],
                        &[],
                        "distribution mujoco==3.12.0 can't be installed \
                         because it has no usable wheels",
                    ))
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let sdist_probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        // Exactly the error `hermetic_build::provision` now returns: retread's
        // own context on the outside, the typed verdict in the chain.
        let sdist_build = |_n: String, _r: Option<String>| {
            Box::pin(async {
                Err(anyhow::Error::new(
                    crate::hermetic_build::HermeticProvisionFailure::RootTooLong {
                        root: "/a/very/long/hermetic/store/root".to_string(),
                        len: 200,
                        budget: 74,
                    },
                )
                .context("provisioning the cache-identified hermetic toolchain"))
            }) as futures::future::BoxFuture<'static, Result<BuiltSdistWheel>>
        };
        let error = auto_route_fixpoint_with_sdist_heal(
            &auto_route_req(),
            &auto_route_opts(),
            solve,
            probe,
            sdist_probe,
            Some(sdist_build),
        )
        .await
        .expect_err("a toolchain that cannot be provisioned must not be healed by a cap");
        let msg = format!("{error:#}");
        for want in [
            "### HERMETIC ROOT",
            "verdict=too-long",
            "budget=74",
            "is not a \
             dependency conflict",
            "refusing to cap it",
        ] {
            assert!(msg.contains(want), "the refusal is missing `{want}`: {msg}");
        }
        let seen = seen_constraints.lock().unwrap();
        assert_eq!(
            seen.len(),
            1,
            "an environmental failure must not provoke a re-solve: {seen:?}",
        );
        assert!(
            !seen[0].iter().any(|c| c.starts_with("mujoco<")),
            "no cap may be emitted for an environmental failure: {seen:?}",
        );
    }

    /// The same refusal for a provision failure that is NOT a length: any
    /// hermetic failure is environmental, and the row carries rattler's own
    /// first line rather than a version cap.
    #[tokio::test]
    async fn any_hermetic_provision_failure_refuses_to_cap_not_just_the_length_one() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let solve = {
            let seen = Arc::clone(&seen);
            move |r: UvClosureRequest| {
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    seen.lock().unwrap().push(r.constraints.constraints.clone());
                    Err(heal_needed(
                        &[("mujoco", "3.12.0")],
                        &[],
                        "distribution mujoco==3.12.0 can't be installed \
                         because it has no usable wheels",
                    ))
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let sdist_probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let sdist_build = |_n: String, _r: Option<String>| {
            Box::pin(async {
                Err(anyhow::Error::new(
                    crate::hermetic_build::HermeticProvisionFailure::Failed {
                        reason: "Error:   x Thread panicked".to_string(),
                    },
                ))
            }) as futures::future::BoxFuture<'static, Result<BuiltSdistWheel>>
        };
        let error = auto_route_fixpoint_with_sdist_heal(
            &auto_route_req(),
            &auto_route_opts(),
            solve,
            probe,
            sdist_probe,
            Some(sdist_build),
        )
        .await
        .expect_err("a provision failure of any kind must not be healed by a cap");
        let msg = format!("{error:#}");
        assert!(
            msg.contains("### HERMETIC PROVISION FAILED reason=Error:   x Thread panicked"),
            "{msg}",
        );
        assert_eq!(seen.lock().unwrap().len(), 1, "no re-solve, no cap");
    }

    /// The retreat is BOUNDED: a package that keeps failing to build at a
    /// fresh version each round stops after [`SDIST_HEAL_MAX_CAPS`] caps
    /// and the error names every cap attempted.
    #[tokio::test]
    async fn heal_cap_retreat_is_bounded_and_names_every_attempt() {
        let rounds = Arc::new(Mutex::new(0usize));
        let versions = ["3.12.0", "3.11.0", "3.10.0", "3.9.0", "3.8.0"];
        let solve = {
            let rounds = Arc::clone(&rounds);
            move |_r: UvClosureRequest| {
                let rounds = Arc::clone(&rounds);
                Box::pin(async move {
                    let mut n = rounds.lock().unwrap();
                    let version = versions[(*n).min(versions.len() - 1)];
                    *n += 1;
                    Err(heal_needed(
                        &[("mujoco", version)],
                        &[],
                        "package `mujoco` has no usable wheels",
                    ))
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let sdist_probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let sdist_build = |_n: String, _r: Option<String>| {
            Box::pin(async { bail!("RuntimeError: MUJOCO_PATH environment variable is not set") })
                as futures::future::BoxFuture<'static, Result<BuiltSdistWheel>>
        };
        let err = auto_route_fixpoint_with_sdist_heal(
            &auto_route_req(),
            &auto_route_opts(),
            solve,
            probe,
            sdist_probe,
            Some(sdist_build),
        )
        .await
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("retreat exceeded 4 caps"), "{msg}");
        for version in versions {
            assert!(msg.contains(&format!("mujoco<{version}")), "{msg}");
        }
    }

    /// `sdist-build = "never"` with a (defensive) sdist-only offender and
    /// no builder: the original error surfaces, no build attempted.
    #[tokio::test]
    async fn heal_never_policy_surfaces_original_error_for_sdist_only() {
        let solve = |_r: UvClosureRequest| {
            Box::pin(async {
                Err(heal_needed(
                    &[("pyperclip", "1.8.2")],
                    &[],
                    "package `pyperclip` has no usable wheels",
                ))
            }) as futures::future::BoxFuture<'static, Result<UvClosure>>
        };
        let probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let sdist_probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let err = auto_route_fixpoint_with_sdist_heal(
            &auto_route_req(),
            &auto_route_opts(),
            solve,
            probe,
            sdist_probe,
            None::<NoBuild>,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("has no usable wheels"), "{err}");
    }

    /// Transitive-prerelease offender: the mock reports a [`HealNeeded`]
    /// with a prerelease entry until the request carries an explicit
    /// first-party pin, at which point the re-solve succeeds. Heals even
    /// with the build rung DISABLED (prerelease is orthogonal to
    /// `sdist-build`).
    #[tokio::test]
    async fn heal_pins_transitive_prerelease_explicitly() {
        let seen_pins = Arc::new(Mutex::new(Vec::new()));
        let solve = {
            let seen_pins = Arc::clone(&seen_pins);
            move |r: UvClosureRequest| {
                let seen_pins = Arc::clone(&seen_pins);
                Box::pin(async move {
                    seen_pins.lock().unwrap().push(r.explicit_pins.clone());
                    if r.explicit_pins.get("tinyobjloader").map(String::as_str) == Some("2.0.0rc13")
                    {
                        parse_pylock_closure(
                            PYLOCK_FIXTURE,
                            &target("3.12", "linux-64"),
                            &BTreeSet::new(),
                            "0.11.15",
                        )
                    } else {
                        Err(heal_needed(
                            &[],
                            &[("tinyobjloader", "2.0.0rc13")],
                            "tinyobjloader was requested with a pre-release marker, but pre-releases weren't enabled",
                        ))
                    }
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let sdist_probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let closure = auto_route_fixpoint_with_sdist_heal(
            &auto_route_req(),
            &auto_route_opts(),
            solve,
            probe,
            sdist_probe,
            None::<NoBuild>,
        )
        .await
        .unwrap();
        // The re-solve saw the explicit first-party pin.
        let pins = seen_pins.lock().unwrap();
        assert_eq!(pins.len(), 2, "one failed solve followed by one healed solve");
        assert!(pins[0].is_empty(), "the initial request has no prerelease pin");
        assert_eq!(
            pins[1],
            BTreeMap::from([("tinyobjloader".to_string(), "2.0.0rc13".to_string())]),
            "the retry must carry exactly the structured offender's pin"
        );
        // Closure resolved (mock returns the standard fixture on success).
        assert!(!closure.wheels.is_empty());
    }

    /// The prerelease pin renders into the synthesized project's DIRECT
    /// dependencies as an explicit `name==version` requirement (uv's
    /// `explicit` policy only honors first-party pre-release specifiers).
    #[test]
    fn synthesize_pyproject_renders_prerelease_pin_as_first_party_dep() {
        let mut req = sample_request();
        req.explicit_pins
            .insert("tinyobjloader".to_string(), "2.0.0rc13".to_string());
        let got = synthesize_pyproject(&req);
        assert!(
            got.contains("\"tinyobjloader==2.0.0rc13\""),
            "prerelease pin must appear as a direct dependency:\n{got}"
        );
    }

    // ---- live subprocess: two-pass transitive-prerelease heal ------------

    /// Build a minimal, valid py3-none-any wheel (a zip with
    /// METADATA/WHEEL/RECORD -- no build backend needed) into `dir`, and
    /// return the PEP 503 index href for it (`<filename>#sha256=<hash>`) so
    /// uv records a hash in the exported lock (uv leaves `hashes = {}` for
    /// a bare `file://` wheel, which `parse_pylock_closure` rejects).
    fn write_test_wheel(dir: &Path, name: &str, version: &str, requires: &[&str]) -> String {
        use sha2::{Digest, Sha256};
        use std::io::Write as _;
        std::fs::create_dir_all(dir).unwrap();
        let filename = format!("{name}-{version}-py3-none-any.whl");
        let di = format!("{name}-{version}.dist-info");
        let mut metadata = format!("Metadata-Version: 2.1\nName: {name}\nVersion: {version}\n");
        for r in requires {
            metadata.push_str(&format!("Requires-Dist: {r}\n"));
        }
        let path = dir.join(&filename);
        {
            let f = std::fs::File::create(&path).unwrap();
            let mut zip = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            for (entry, body) in [
                (format!("{di}/METADATA"), metadata.clone()),
                (
                    format!("{di}/WHEEL"),
                    "Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n".to_string(),
                ),
                (
                    format!("{di}/RECORD"),
                    format!("{di}/METADATA,,\n{di}/WHEEL,,\n{di}/RECORD,,\n"),
                ),
            ] {
                zip.start_file(&entry, opts).unwrap();
                zip.write_all(body.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        let hash = format!("{:x}", Sha256::digest(std::fs::read(&path).unwrap()));
        format!("{filename}#sha256={hash}")
    }

    /// The pinned uv 0.12.5 resolves issue #10's transitive prerelease
    /// directly: `if-necessary-or-explicit` is now an alias for stable-first
    /// `if-necessary`, which falls back when no stable candidate satisfies
    /// the constraints. A stable `bstub==0.9` must not prevent selecting
    /// the transitive exact pin `bstub==1.0rc1`.
    ///
    /// Exercise both the direct closure and production wrapper with real
    /// local wheels. The deterministic `heal_pins_transitive_prerelease_explicitly`
    /// test separately covers a structured HealNeeded and exact retry pin.
    #[tokio::test]
    async fn transitive_prerelease_resolves_offline() {
        if detect_uv().await.is_err() {
            eprintln!("skipping: uv not found on PATH");
            return;
        }
        let tmp =
            std::env::temp_dir().join(format!("retread-prerelease-heal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let idx = tmp.join("index");
        let bstub_dir = idx.join("bstub");
        let astub_dir = idx.join("astub");
        let b_stable = write_test_wheel(&bstub_dir, "bstub", "0.9", &[]);
        let b_pre = write_test_wheel(&bstub_dir, "bstub", "1.0rc1", &[]);
        let a = write_test_wheel(&astub_dir, "astub", "1.0", &["bstub==1.0rc1"]);
        std::fs::write(
            bstub_dir.join("index.html"),
            format!("<a href=\"{b_stable}\">s</a><a href=\"{b_pre}\">p</a>"),
        )
        .unwrap();
        std::fs::write(
            astub_dir.join("index.html"),
            format!("<a href=\"{a}\">a</a>"),
        )
        .unwrap();
        let index_url = format!("file://{}/", idx.display());

        let mk_req = || UvClosureRequest {
            bundle: "prerelease-smoke".into(),
            python_version: "3.12".into(),
            conda_subdir: "linux-64".into(),
            dependencies: vec!["astub".into()],
            dependency_provenance: BTreeMap::new(),
            constraints: ConstraintSet::default(),
            overrides: vec![],
            no_emit_packages: vec![],
            index_urls: vec![index_url.clone()],
            built_wheel_sources: BTreeMap::new(),
            explicit_pins: BTreeMap::new(),
            workspace_owned: WorkspaceOwnedPlan::default(),
            offline: false,
        };

        // Current uv resolves this closure in Pass A without requesting a heal.
        let direct = compute_closure(
            &mk_req(),
            &tmp.join("projA"),
            &tmp.join("cache"),
            None,
            crate::config::SdistBuildPolicy::Auto,
        )
        .await
        .expect("uv 0.12.5 must resolve the transitive prerelease directly");
        assert_eq!(
            direct.pins,
            BTreeMap::from([
                ("astub".to_string(), "1.0".to_string()),
                ("bstub".to_string(), "1.0rc1".to_string()),
            ]),
            "the exact transitive prerelease must win over the incompatible stable release"
        );
        assert!(
            direct.wheels.iter().any(|w| w.name == "bstub" && w.version == "1.0rc1"),
            "the direct closure must include bstub's prerelease wheel"
        );

        // The production wrapper must preserve the same successful closure.
        let project = tmp.join("projB");
        let cache = tmp.join("cache");
        let solve = {
            let project = project.clone();
            let cache = cache.clone();
            move |r: UvClosureRequest| {
                let project = project.clone();
                let cache = cache.clone();
                Box::pin(async move {
                    compute_closure(
                        &r,
                        &project,
                        &cache,
                        None,
                        crate::config::SdistBuildPolicy::Auto,
                    )
                    .await
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let sdist_probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let opts = AutoRouteOptions {
            enabled: true,
            protected: BTreeSet::from(["astub".to_string()]),
            ..Default::default()
        };
        let closure = auto_route_fixpoint_with_sdist_heal(
            &mk_req(),
            &opts,
            solve,
            probe,
            sdist_probe,
            None::<NoBuild>,
        )
        .await
        .expect("the production wrapper must resolve the transitive prerelease");
        assert_eq!(
            closure.pins.get("bstub").map(String::as_str),
            Some("1.0rc1"),
            "final lock must pin bstub at the transitive prerelease"
        );
        assert!(
            closure
                .wheels
                .iter()
                .any(|w| w.name == "bstub" && w.version == "1.0rc1"),
            "bstub's 1.0rc1 wheel must be in the closure"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Write a minimal legacy zip sdist (`<name>-<version>.zip`) carrying
    /// STATIC PEP 643 metadata (`PKG-INFO`, Metadata-Version 2.2) so uv's
    /// Pass B can resolve it WITHOUT invoking a build backend
    /// (offline-safe; zip rather than tar.gz to reuse the existing `zip`
    /// dependency). Returns the PEP 503 index href
    /// (`<filename>#sha256=<hash>`).
    fn write_test_sdist(dir: &Path, name: &str, version: &str) -> String {
        use sha2::{Digest, Sha256};
        use std::io::Write as _;
        std::fs::create_dir_all(dir).unwrap();
        let filename = format!("{name}-{version}.zip");
        let path = dir.join(&filename);
        {
            let f = std::fs::File::create(&path).unwrap();
            let mut zip = zip::ZipWriter::new(f);
            zip.start_file(
                format!("{name}-{version}/PKG-INFO"),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(
                format!("Metadata-Version: 2.2\nName: {name}\nVersion: {version}\n").as_bytes(),
            )
            .unwrap();
            zip.finish().unwrap();
        }
        let hash = format!("{:x}", Sha256::digest(std::fs::read(&path).unwrap()));
        format!("{filename}#sha256={hash}")
    }

    /// End-to-end reproduction of issue #10's sdist-only half AND the
    /// isaac-pack return-path regression, fully offline, at the REAL
    /// `compute_closure` seam (the layer that answered the failing RPC).
    /// `astub==1.0` (wheel) depends on `tstub==1.0`, which the index
    /// carries ONLY as an sdist -- Pass A fails with uv's "building from
    /// source is disabled" hint (the exact issue-#10 phrasing the old
    /// regexes missed), Pass B resolves via the sdist's static metadata
    /// and names `tstub` structurally, rung 2 "builds" a wheel (mock
    /// builder writing a REAL wheel file), and the healed relock must
    /// succeed -- proving the FUNCTION RETURN is the healed closure, not
    /// just on-disk artifacts. Regression guard for the isaac-pack repro
    /// where the built wheel's `[tool.uv.sources]` entry alone was
    /// invisible to the resolver for a TRANSITIVE dependency (no
    /// first-party pin), the healed relock re-failed identically, and the
    /// heal surfaced Pass A's error to the RPC despite healed artifacts
    /// sitting on disk.
    #[tokio::test]
    async fn sdist_only_transitive_two_pass_heal_returns_healed_closure_offline() {
        if detect_uv().await.is_err() {
            eprintln!("skipping: uv not found on PATH");
            return;
        }
        let tmp = std::env::temp_dir().join(format!("retread-sdist-heal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let idx = tmp.join("index");
        let astub_dir = idx.join("astub");
        let tstub_dir = idx.join("tstub");
        let a = write_test_wheel(&astub_dir, "astub", "1.0", &["tstub==1.0"]);
        let t = write_test_sdist(&tstub_dir, "tstub", "1.0");
        std::fs::write(
            astub_dir.join("index.html"),
            format!("<a href=\"{a}\">a</a>"),
        )
        .unwrap();
        std::fs::write(
            tstub_dir.join("index.html"),
            format!("<a href=\"{t}\">t</a>"),
        )
        .unwrap();
        let index_url = format!("file://{}/", idx.display());

        let req = UvClosureRequest {
            bundle: "sdist-smoke".into(),
            python_version: "3.12".into(),
            conda_subdir: crate::glibc::current_pixi_platform().into(),
            dependencies: vec!["astub".into()],
            dependency_provenance: BTreeMap::new(),
            constraints: ConstraintSet::default(),
            overrides: vec![],
            no_emit_packages: vec![],
            index_urls: vec![index_url],
            built_wheel_sources: BTreeMap::new(),
            explicit_pins: BTreeMap::new(),
            workspace_owned: WorkspaceOwnedPlan::default(),
            offline: false,
        };
        let project = tmp.join("proj");
        let cache = tmp.join("cache");
        let solve = {
            let project = project.clone();
            let cache = cache.clone();
            move |r: UvClosureRequest| {
                let project = project.clone();
                let cache = cache.clone();
                Box::pin(async move {
                    compute_closure(
                        &r,
                        &project,
                        &cache,
                        None,
                        crate::config::SdistBuildPolicy::Auto,
                    )
                    .await
                }) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let sdist_probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        // Rung-2 builder: writes a REAL wheel file (what
        // `handler::build_sdist_wheel` would produce from the sdist), so
        // the relock's `[tool.uv.sources]` path + first-party pin resolve
        // against an actual artifact.
        let wheels_dir = tmp.join("built-wheels");
        let sdist_build = {
            let wheels_dir = wheels_dir.clone();
            move |name: String, req: Option<String>| {
                let wheels_dir = wheels_dir.clone();
                Box::pin(async move {
                    assert_eq!(name, "tstub");
                    assert_eq!(
                        req.as_deref(),
                        Some("==1.0"),
                        "build rung must receive the exact Pass-B-resolved version"
                    );
                    let href = write_test_wheel(&wheels_dir, "tstub", "1.0", &[]);
                    let filename = href.split('#').next().unwrap().to_string();
                    Ok(BuiltSdistWheel {
                        pypi_name: "tstub".to_string(),
                        version: "1.0".to_string(),
                        wheel_path: wheels_dir.join(&filename),
                        sha256: href.split("sha256=").nth(1).unwrap().to_string(),
                        filename,
                        sdist_source: sdist_source_fixture("tstub", "1.0"),
                    })
                }) as futures::future::BoxFuture<'static, Result<BuiltSdistWheel>>
            }
        };
        let opts = AutoRouteOptions {
            enabled: true,
            protected: BTreeSet::from(["astub".to_string()]),
            ..Default::default()
        };
        let closure = auto_route_fixpoint_with_sdist_heal(
            &req,
            &opts,
            solve,
            probe,
            sdist_probe,
            Some(sdist_build),
        )
        .await
        .expect("the RETURNED result must be the healed closure, not Pass A's error");
        assert_eq!(
            closure.pins.get("tstub").map(String::as_str),
            Some("1.0"),
            "healed closure must pin the sdist-only transitive dep"
        );
        let built = closure
            .wheels
            .iter()
            .find(|w| w.name == "tstub")
            .expect("built wheel spliced into the returned closure");
        assert!(matches!(built.origin, Origin::Built));
        assert!(built.must_ship);
        assert!(
            closure.wheels.iter().any(|w| w.name == "astub"),
            "the requirer's own index wheel stays in the closure"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // -- issue #10 perf: closure-reuse fingerprint stability -------------

    #[test]
    fn fingerprint_is_stable_for_identical_inputs() {
        // The whole cross-run reuse guard hinges on this: identical
        // resolution inputs must hash to the same fingerprint, or the
        // healed uv.lock is discarded and re-resolved every run.
        let args = vec!["lock".to_string(), "--no-build".to_string()];
        let export = vec!["export".to_string()];
        let a = closure_inputs_fingerprint(
            "[project]\nname='x'\n",
            &args,
            &export,
            "0.11.0",
            "target-a",
        );
        let b = closure_inputs_fingerprint(
            "[project]\nname='x'\n",
            &args,
            &export,
            "0.11.0",
            "target-a",
        );
        assert_eq!(a, b);
    }

    #[test]
    fn v3_uv_namespaces_use_resolution_and_artifact_identities() {
        let base = Path::new("/tmp/uv-project");
        let cache = Path::new("/tmp/uv-cache");
        let x86 = ResolutionTarget::from_parts("3.11", "linux-64", Some((2, 35)));
        let arm = ResolutionTarget::from_parts("3.11", "linux-aarch64", Some((2, 35)));
        let x86_project = resolution_project_dir(base, &x86);
        let arm_project = resolution_project_dir(base, &arm);
        assert_ne!(x86_project, arm_project);
        assert!(
            x86_project
                .components()
                .any(|part| part.as_os_str() == "v3")
        );
        assert_eq!(x86_project.file_name().unwrap().to_string_lossy().len(), 64);
        let x86_cache = artifact_uv_cache_dir(cache, &x86);
        let arm_cache = artifact_uv_cache_dir(cache, &arm);
        assert_ne!(x86_cache, arm_cache);
        assert_eq!(x86_cache.file_name().unwrap().to_string_lossy().len(), 64);
    }

    // -- N27-RETREAD-71: the backend's uv cache root, as the harness reads it --

    #[test]
    fn announced_backend_uv_cache_root_is_the_directory_uv_is_given() {
        // MERGE-B36 relock 2 scanned `$UV_CACHE_DIR` for a backend that had
        // built under `<retread cache dir>/uv-cache/v3/<artifact identity>` and
        // reported `scanned=0 reason=no-sdists-v9-pypi` for dists it had just
        // watched uv prepare. The announce wrapper is now the ONLY way the
        // resolve path names this directory, so the row cannot name one uv did
        // not get -- and these are the two swaps that would be invisible.
        let cache = Path::new("/tmp/uv-cache");
        let target = ResolutionTarget::from_parts("3.11", "linux-64", Some((2, 35)));
        let announced = announced_artifact_uv_cache_dir(cache, &target, "isaaclab-2-3x-pack");
        assert_eq!(announced, artifact_uv_cache_dir(cache, &target));
        // (a) the LEAF, not the base a harvester would have to re-derive.
        assert_eq!(announced.parent().unwrap(), cache.join("v3"));
        // (b) the ARTIFACT identity, not its `resolution_identity` sibling:
        //     both are 64 hex under one `v3/`, and only one of them is where uv
        //     writes `sdists-v9/pypi/<name>/<version>/<rev>/metadata.msgpack`.
        let leaf = announced.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(leaf, target.artifact_cache_identity());
        assert_ne!(leaf, target.resolution_identity());
    }

    #[test]
    fn the_backend_uv_cache_root_row_parses_the_way_the_harvester_reads_it() {
        // The reader is `sdist_metadata_harvest.sh`, which takes everything
        // after the LAST `cache_root=` to end of row and scans that directory.
        // A field appended after the path silently feeds it a path plus junk,
        // which shows up as another honest-looking `scanned=0`.
        let row = backend_uv_cache_root_row("pack", "abc123", Path::new("/x/uv-cache/v3/abc123"));
        assert!(row.starts_with(BACKEND_UV_CACHE_ROOT_MESSAGE));
        assert_eq!(
            row.rsplit_once("cache_root=").unwrap().1,
            "/x/uv-cache/v3/abc123"
        );
        assert!(row.contains(" bundle=pack "));
        assert!(row.contains(" target=abc123 "));
    }

    #[test]
    fn invalid_cached_closure_removes_lock_pylock_and_meta_together() {
        let tmp = std::env::temp_dir().join(format!(
            "retread-invalid-closure-{}-{}",
            std::process::id(),
            CLOSURE_META_TMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        for filename in ["uv.lock", PYLOCK_FILE, META_FILE] {
            std::fs::write(tmp.join(filename), b"partial/corrupt").unwrap();
        }
        std::fs::write(tmp.join("user-sentinel"), b"keep").unwrap();
        invalidate_cached_closure(&tmp).unwrap();
        for filename in ["uv.lock", PYLOCK_FILE, META_FILE] {
            assert!(!tmp.join(filename).exists());
        }
        assert_eq!(std::fs::read(tmp.join("user-sentinel")).unwrap(), b"keep");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn fingerprint_changes_when_manifest_changes() {
        let args = vec!["lock".to_string()];
        let export = vec!["export".to_string()];
        let base =
            closure_inputs_fingerprint("deps=['a==1']", &args, &export, "0.11.0", "target-a");
        // A changed synthesized pyproject (e.g. a new explicit pin) must
        // invalidate: otherwise a pinned lock would be reused for a
        // different (pinless) request.
        assert_ne!(
            base,
            closure_inputs_fingerprint("deps=['a==2']", &args, &export, "0.11.0", "target-a")
        );
        // A changed flag vector (index set, prerelease policy) invalidates.
        assert_ne!(
            base,
            closure_inputs_fingerprint(
                "deps=['a==1']",
                &["lock".into(), "--x".into()],
                &export,
                "0.11.0",
                "target-a",
            )
        );
        // A changed EXPORT vector (--no-emit-package set) invalidates: the
        // full-skip path reuses the exported pylock, whose contents depend
        // on the exclusion list.
        assert_ne!(
            base,
            closure_inputs_fingerprint(
                "deps=['a==1']",
                &args,
                &["export".into(), "--no-emit-package".into(), "x".into()],
                "0.11.0",
                "target-a",
            )
        );
        // A uv upgrade invalidates.
        assert_ne!(
            base,
            closure_inputs_fingerprint("deps=['a==1']", &args, &export, "0.12.0", "target-a")
        );
        assert_ne!(
            base,
            closure_inputs_fingerprint("deps=['a==1']", &args, &export, "0.11.0", "target-b")
        );
    }

    // -- issue #10 perf: persisted heal-facts round-trip -----------------

    #[test]
    fn heal_facts_round_trip_and_stale_wheel_dropped() {
        let tmp = std::env::temp_dir().join(format!("retread-healfacts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        // Facts path is a SIBLING of uv-projects under the cache dir; keyed
        // per (bundle, python, subdir). Verify the layout survives being
        // outside any uv project dir.
        let facts_file = heal_facts_path(&tmp, "isaac-pack", "3.12", "linux-64");
        assert!(facts_file.starts_with(tmp.join("retread-heal-facts")));

        // A real wheel on disk (kept) and a phantom path (dropped on load).
        let live_wheel = tmp.join("live-1.0-py3-none-any.whl");
        std::fs::write(&live_wheel, b"pk").unwrap();
        let facts = HealFacts {
            stamp: "stamp-under-state-1".to_string(),
            workspace_overrides: vec![],
            routed: vec![AutoRoutedPackage {
                pypi_name: "routed-pkg".into(),
                conda_name: "routed-pkg".into(),
                pypi_version: "1.0".into(),
                conda_version: "1.0".into(),
                channel: "conda-forge".into(),
                input_requirements: vec![AutoRouteInputRequirement {
                    specifiers: ">=0.9,<2".into(),
                    source: "uv constraint `routed-pkg>=0.9,<2`".into(),
                    provenance: Provenance::UvConstraint,
                    role: AutoRouteInputRole::Constraint,
                }],
                origin: RouteOrigin::PersistedFacts,
            }],
            built: vec![
                BuiltSdistWheel {
                    pypi_name: "live".into(),
                    version: "1.0".into(),
                    filename: "live-1.0-py3-none-any.whl".into(),
                    wheel_path: live_wheel.clone(),
                    sha256: "a".repeat(64),
                    sdist_source: sdist_source_fixture("live", "1.0"),
                },
                BuiltSdistWheel {
                    pypi_name: "gone".into(),
                    version: "2.0".into(),
                    filename: "gone-2.0-py3-none-any.whl".into(),
                    wheel_path: tmp.join("does-not-exist.whl"),
                    sha256: "b".repeat(64),
                    sdist_source: sdist_source_fixture("gone", "2.0"),
                },
            ],
            prereleased: vec![PrereleasePin {
                pypi_name: "pre".into(),
                version: "3.0rc1".into(),
            }],
        };

        save_heal_facts(&facts_file, &facts);
        let loaded = load_heal_facts(&facts_file, "stamp-under-state-1");
        assert_eq!(loaded.routed.len(), 1);
        assert_eq!(
            loaded.routed[0].input_requirements, facts.routed[0].input_requirements,
            "typed restore provenance must survive persisted heal-facts"
        );
        assert_eq!(loaded.prereleased.len(), 1);
        // Stale built-wheel (missing from store) is dropped; live one kept.
        assert_eq!(loaded.built.len(), 1);
        assert_eq!(loaded.built[0].pypi_name, "live");

        // B1 (a)/(c): facts stamped under manifest/routing state 1 are
        // DISCARDED WHOLESALE when loaded under state 2 -- no partial
        // replay of pins learned under a different manifest.
        let stale = load_heal_facts(&facts_file, "stamp-under-state-2");
        assert!(
            stale.is_empty(),
            "stamp mismatch must discard all facts, got {stale:?}"
        );

        // Saving empty facts removes the file (a pack that stopped needing
        // a heal must not keep injecting dead pins).
        save_heal_facts(&facts_file, &HealFacts::default());
        assert!(load_heal_facts(&facts_file, "stamp-under-state-1").is_empty());
        assert!(!facts_file.exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The origin tag is diagnostics carried on a PERSISTED record, so it has
    /// to survive the ledger both ways: a tagged route must round-trip, and a
    /// ledger written before the field existed must still load (as
    /// `Unknown`) instead of being discarded as unreadable -- discarding it
    /// would silently force a full re-heal on every workspace that upgrades.
    #[test]
    fn route_origin_survives_ledger_roundtrip() {
        let tmp = std::env::temp_dir().join(format!(
            "retread-route-origin-roundtrip-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let facts_file = heal_facts_path(&tmp, "isaac-pack", "3.12", "linux-64");
        let facts = HealFacts {
            stamp: "origin-stamp".to_string(),
            workspace_overrides: vec![],
            routed: vec![
                AutoRoutedPackage {
                    pypi_name: "zipp".into(),
                    conda_name: "zipp".into(),
                    pypi_version: "3.19.2".into(),
                    conda_version: "3.19.2".into(),
                    channel: "conda-forge".into(),
                    input_requirements: vec![],
                    origin: RouteOrigin::PersistedFacts,
                },
                AutoRoutedPackage {
                    pypi_name: "pyperclip".into(),
                    conda_name: "pyperclip".into(),
                    pypi_version: "1.8.2".into(),
                    conda_version: "1.8.2".into(),
                    channel: "conda-forge".into(),
                    input_requirements: vec![],
                    origin: RouteOrigin::SdistHeal,
                },
            ],
            built: vec![],
            prereleased: vec![],
        };
        save_heal_facts(&facts_file, &facts);
        let loaded = load_heal_facts(&facts_file, "origin-stamp");
        assert_eq!(
            loaded
                .routed
                .iter()
                .map(|route| route.origin)
                .collect::<Vec<_>>(),
            vec![RouteOrigin::PersistedFacts, RouteOrigin::SdistHeal],
            "route origins must survive the ledger"
        );

        // A v3-era ledger: same schema, no `origin` key anywhere.
        let legacy = serde_json::json!({
            "stamp": "origin-stamp",
            "workspace_overrides": [],
            "routed": [{
                "pypi_name": "zipp",
                "conda_name": "zipp",
                "pypi_version": "3.19.2",
                "conda_version": "3.19.2",
                "channel": "conda-forge"
            }],
            "built": [],
            "prereleased": []
        });
        std::fs::write(&facts_file, serde_json::to_string(&legacy).unwrap()).unwrap();
        let legacy_loaded = load_heal_facts(&facts_file, "origin-stamp");
        assert_eq!(legacy_loaded.routed.len(), 1, "v3 ledgers must still load");
        assert_eq!(
            legacy_loaded.routed[0].origin,
            RouteOrigin::Unknown,
            "a pre-origin record must default rather than fail the load"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Every route the ordinary sweep emits is stamped `Fixpoint`, so a
    /// `PersistedFacts` tag in a failure report can only mean the ledger.
    #[test]
    fn plan_auto_route_round_tags_fixpoint_origin() {
        let req = auto_route_req();
        let closure = parse_pylock_closure(
            PYLOCK_FIXTURE,
            &target("3.12", "linux-64"),
            &BTreeSet::new(),
            "x",
        )
        .unwrap();
        let mut hits = BTreeMap::new();
        hits.insert(
            "typing-extensions".to_string(),
            RouteProbeHit {
                conda_version: "1".into(),
                channel: "c/linux-64".into(),
                depends: Vec::new(),
            },
        );

        let routes = plan_auto_route_round(&closure, &req, &auto_route_opts(), &[], &hits).unwrap();

        assert!(!routes.is_empty(), "the fixture must produce a route");
        assert!(
            routes.iter().all(|r| r.origin == RouteOrigin::Fixpoint),
            "the fixpoint sweep is the origin of the routes it discovers: {routes:?}"
        );
    }

    #[test]
    fn workspace_fact_override_only_heal_facts_round_trip() {
        let tmp = std::env::temp_dir().join(format!(
            "retread-workspace-overrides-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let facts_file = heal_facts_path(&tmp, "isaac-pack", "3.12", "linux-64");
        let facts = HealFacts {
            stamp: "workspace-state-1".to_string(),
            workspace_overrides: vec![
                WorkspaceFactOverride {
                    pypi_name: "torch".to_string(),
                    version: "2.10.0".to_string(),
                },
                WorkspaceFactOverride {
                    pypi_name: "torchvision".to_string(),
                    version: "0.25.0".to_string(),
                },
                WorkspaceFactOverride {
                    pypi_name: "torchaudio".to_string(),
                    version: "2.10.0".to_string(),
                },
            ],
            ..Default::default()
        };
        assert!(!facts.is_empty(), "override-only facts must be persisted");
        save_heal_facts(&facts_file, &facts);

        let loaded = load_heal_facts(&facts_file, "workspace-state-1");
        assert_eq!(loaded.workspace_overrides, facts.workspace_overrides);
        assert!(loaded.routed.is_empty());
        assert!(loaded.built.is_empty());
        assert!(loaded.prereleased.is_empty());

        let stale = load_heal_facts(&facts_file, "workspace-state-2");
        assert!(
            stale.is_empty(),
            "workspace solution changes must discard learned overrides"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn legacy_drop_heal_fact_is_rejected_by_prelock_schema() {
        let tmp =
            std::env::temp_dir().join(format!("retread-legacy-drop-facts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let facts_file = heal_facts_path(&tmp, "opencv-pack", "3.12", "linux-64");
        let legacy = serde_json::json!({
            "stamp": "legacy-v3-owned-drop",
            "workspace_overrides": [{
                "pypi_name": "opencv-python",
                "version": "4.10.0",
                "drop": true
            }],
            "routed": [],
            "built": [],
            "prereleased": []
        });
        std::fs::create_dir_all(facts_file.parent().unwrap()).unwrap();
        std::fs::write(&facts_file, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let current_stamp = heal_facts_stamp(
            &sample_request(),
            &AutoRouteOptions::default(),
            crate::config::SdistBuildPolicy::Auto,
        );
        assert_ne!(current_stamp, legacy["stamp"].as_str().unwrap());
        assert!(
            load_heal_facts(&facts_file, &current_stamp).is_empty(),
            "the removed late-drop fact must never replay into the pre-lock design"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// B1: the stamp must move with every fact-validity input class --
    /// manifest deps, constraints, overrides, and each routing knob.
    #[test]
    fn heal_facts_stamp_tracks_resolution_inputs() {
        let base_req = || UvClosureRequest {
            bundle: "b".into(),
            python_version: "3.12".into(),
            conda_subdir: "linux-64".into(),
            dependencies: vec!["foo==1.0".into()],
            dependency_provenance: BTreeMap::new(),
            constraints: ConstraintSet {
                constraints: vec!["bar<2".into()],
                provenance: BTreeMap::new(),
                auto_route_constraint_indices: BTreeSet::new(),
            },
            overrides: vec!["baz>=1".into()],
            no_emit_packages: vec!["python".into()],
            index_urls: vec!["https://pypi.org/simple/".into()],
            built_wheel_sources: BTreeMap::new(),
            explicit_pins: BTreeMap::new(),
            workspace_owned: WorkspaceOwnedPlan::default(),
            offline: false,
        };
        let base_opts = || AutoRouteOptions {
            enabled: true,
            route_policy: crate::config::RoutePolicy::Minimal,
            route_include: ["inc".to_string()].into(),
            keep_pypi: ["kp".to_string()].into(),
            protected: ["root".to_string()].into(),
            name_map: BTreeMap::new(),
            force_conda: BTreeSet::new(),
            abi_anchor_pins: BTreeMap::new(),
            workspace_conda_versions: BTreeMap::new(),
            workspace_fact_fingerprint: String::new(),
        };
        // Holds the `sdist-build` policy fixed at the default while probing
        // the manifest/routing input classes; the policy gets its own
        // invariant below.
        let stamp = |req: &UvClosureRequest, opts: &AutoRouteOptions| {
            heal_facts_stamp(req, opts, crate::config::SdistBuildPolicy::Auto)
        };
        let base = stamp(&base_req(), &base_opts());
        // Identical inputs -> identical stamp.
        assert_eq!(base, stamp(&base_req(), &base_opts()));

        // (a) manifest dep change (add/remove/bump) invalidates.
        let mut r = base_req();
        r.dependencies = vec!["foo==2.0".into()];
        assert_ne!(base, stamp(&r, &base_opts()));
        let mut r = base_req();
        r.dependencies.clear();
        assert_ne!(base, stamp(&r, &base_opts()));
        // Constraint / override change invalidates.
        let mut r = base_req();
        r.constraints.constraints = vec!["bar<3".into()];
        assert_ne!(base, stamp(&r, &base_opts()));
        let mut r = base_req();
        r.overrides.clear();
        assert_ne!(base, stamp(&r, &base_opts()));

        // (c) each routing knob invalidates.
        let mut o = base_opts();
        o.route_policy = crate::config::RoutePolicy::Aggressive;
        assert_ne!(base, stamp(&base_req(), &o));
        let mut o = base_opts();
        o.keep_pypi.insert("torch".into());
        assert_ne!(base, stamp(&base_req(), &o));
        let mut o = base_opts();
        o.force_conda.insert("numpy".into());
        assert_ne!(base, stamp(&base_req(), &o));
        let mut o = base_opts();
        o.route_include.insert("scipy".into());
        assert_ne!(base, stamp(&base_req(), &o));
        let mut o = base_opts();
        o.name_map = mapped_name_map(&[("torch", "pytorch")]);
        assert_ne!(base, stamp(&base_req(), &o));
        // Python bump invalidates.
        let mut r = base_req();
        r.python_version = "3.13".into();
        assert_ne!(base, stamp(&r, &base_opts()));

        // (d) the `sdist-build` policy is a fact-validity input: it selects
        // the Pass-B relaxation, so facts learned under `auto` (which may
        // build/persist sdist wheels) must not replay under `never`, and
        // vice versa. Two policies over IDENTICAL request+routing must yield
        // DIFFERENT stamps.
        let auto = heal_facts_stamp(
            &base_req(),
            &base_opts(),
            crate::config::SdistBuildPolicy::Auto,
        );
        let never = heal_facts_stamp(
            &base_req(),
            &base_opts(),
            crate::config::SdistBuildPolicy::Never,
        );
        assert_eq!(base, auto, "default policy stamp must equal the Auto stamp");
        assert_ne!(
            auto, never,
            "sdist-build policy change must move the heal-facts stamp",
        );
    }

    #[test]
    fn heal_facts_stamp_is_scoped_to_backend_version() {
        let req = sample_request();
        let opts = AutoRouteOptions::default();
        let target = ResolutionTarget::for_subdir("3.12", "linux-64");
        let stamp = |version| {
            heal_facts_stamp_for_target_and_backend_version(
                &req,
                &opts,
                crate::config::SdistBuildPolicy::Auto,
                &target,
                version,
            )
        };

        assert_eq!(stamp("4.10.26"), stamp("4.10.26"));
        assert_ne!(stamp("4.10.25"), stamp("4.10.26"));
    }

    /// B1 (b) wedge self-recovery: a SEEDED built-wheel fact at a stale
    /// version (bar 1.5, e.g. loaded from a facts file written before a
    /// dependency bump) must not suppress the heal when the solve fails
    /// needing bar 2.5 -- the stale ledger entry is dropped, bar is rebuilt
    /// at 2.5, and the retry succeeds with the fresh fact in the ledger.
    #[tokio::test]
    async fn stale_seeded_built_fact_is_dropped_and_rehealed() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let attempts = Arc::new(AtomicUsize::new(0));
        let solve = {
            let attempts = Arc::clone(&attempts);
            move |req: UvClosureRequest| {
                let n = attempts.fetch_add(1, Ordering::SeqCst);
                let fut = async move {
                    if n == 0 {
                        // First attempt: the stale bar==1.5 pin is in the
                        // request (seeded), and the solve fails naming bar
                        // 2.5 as the sdist-only offender.
                        assert_eq!(
                            req.explicit_pins.get("bar").map(String::as_str),
                            Some("1.5"),
                            "seeded stale fact must be injected on attempt 0"
                        );
                        Err(anyhow::Error::new(HealNeeded {
                            sdist_only: vec![("bar".to_string(), "2.5".to_string())],
                            prerelease: vec![],
                            original_error: "bar needs 2.5".to_string(),
                        }))
                    } else {
                        // Retry: the stale pin must be REPLACED by 2.5.
                        assert_eq!(
                            req.explicit_pins.get("bar").map(String::as_str),
                            Some("2.5"),
                            "retry must carry the freshly-healed pin"
                        );
                        Ok(UvClosure {
                            wheels: vec![],
                            pins: BTreeMap::new(),
                            auto_routed: vec![],
                            auto_dropped: BTreeSet::new(),
                            uv_version: "test".into(),
                            effective_input_requirements: None,
                            dependency_graph: UvDependencyGraph::default(),
                        })
                    }
                };
                Box::pin(fut) as futures::future::BoxFuture<'static, Result<UvClosure>>
            }
        };
        let sdist_probe = |_n: String, _s: String| {
            Box::pin(async { None }) as futures::future::BoxFuture<'static, Option<RouteProbeHit>>
        };
        let sdist_build = Some(|name: String, req: Option<String>| {
            Box::pin(async move {
                assert_eq!(req.as_deref(), Some("==2.5"));
                Ok(BuiltSdistWheel {
                    pypi_name: name,
                    version: "2.5".to_string(),
                    filename: "bar-2.5-py3-none-any.whl".to_string(),
                    wheel_path: PathBuf::from("/nonexistent/bar-2.5-py3-none-any.whl"),
                    sha256: "c".repeat(64),
                    sdist_source: sdist_source_fixture("bar", "2.5"),
                })
            }) as futures::future::BoxFuture<'static, Result<BuiltSdistWheel>>
        });

        // Ledger seeded with the STALE persisted fact: bar 1.5.
        let built = Arc::new(std::sync::Mutex::new(vec![BuiltSdistWheel {
            pypi_name: "bar".to_string(),
            version: "1.5".to_string(),
            filename: "bar-1.5-py3-none-any.whl".to_string(),
            wheel_path: PathBuf::from("/nonexistent/bar-1.5-py3-none-any.whl"),
            sha256: "d".repeat(64),
            sdist_source: sdist_source_fixture("bar", "1.5"),
        }]));
        let routed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let prereleased = Arc::new(std::sync::Mutex::new(Vec::new()));

        let mut healing = with_sdist_heal(
            "wedge-test".to_string(),
            solve,
            sdist_probe,
            sdist_build,
            Arc::clone(&routed),
            Arc::clone(&built),
            Arc::clone(&prereleased),
        );
        let req = UvClosureRequest {
            bundle: "wedge-test".into(),
            python_version: "3.12".into(),
            conda_subdir: "linux-64".into(),
            dependencies: vec!["foo==2.0".into()],
            dependency_provenance: BTreeMap::new(),
            constraints: ConstraintSet::default(),
            overrides: vec![],
            no_emit_packages: vec![],
            index_urls: vec![],
            built_wheel_sources: BTreeMap::new(),
            explicit_pins: BTreeMap::new(),
            workspace_owned: WorkspaceOwnedPlan::default(),
            offline: false,
        };
        healing(req).await.expect("wedge must self-recover");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "fail once, heal, succeed"
        );
        // Ledger now holds ONLY the fresh fact.
        let b = built.lock().unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(
            (b[0].pypi_name.as_str(), b[0].version.as_str()),
            ("bar", "2.5")
        );
    }

    /// The VERBATIM stderr the child uv wrote in job 5683236 (C1 arm A,
    /// binsnap `integration-e048562`, bundle `isaaclab-2.3x-pack`), taken from
    /// that run's own `retread-conflict.json`. Every non-DEBUG line is present
    /// in place; the DEBUG noise is sampled, and the sample deliberately keeps
    /// the decisive `Unknown platform tag in wheel tag: win_ia64` row and
    /// several routine `manylinux` rows, because those are the two substrings
    /// that made the old classifier fire.
    const C1_5683236_UV_STDERR: &str =
        include_str!("testdata/c1_5683236_isaaclab_uv_stderr.txt");

    /// p6h (i): the child's own DEBUG rows must not be able to make a closure
    /// failure look like a manylinux platform-tag rejection.
    ///
    /// This is the whole of why `integration/4.12` @ e048562 could not lock the
    /// canonical manifest: p6f gave the child uv `-v`, its DEBUG rows landed in
    /// the SAME stderr the classifiers read, and the loose
    /// `("platform tag" AND "manylinux")` test matched log noise. The closure
    /// then `bail!`ed before the learned-fact yield that drops the offending
    /// sibling pin.
    #[test]
    fn p6h_child_debug_rows_do_not_make_a_closure_failure_a_platform_tag_conflict() {
        let raw = C1_5683236_UV_STDERR;
        // The fixture really does contain both trigger substrings -- if it did
        // not, this test would pass for the wrong reason.
        assert!(
            raw.contains("Unknown platform tag"),
            "fixture must carry the DEBUG row that triggered the misclassification"
        );
        assert!(raw.contains("manylinux"), "fixture must carry manylinux rows");

        let clean = strip_child_log_lines(raw);

        // 1. Stripping removes the log and keeps the error.
        assert!(
            clean.len() < raw.len() / 2,
            "the child's DEBUG rows dominate the stream; got {} of {} bytes",
            clean.len(),
            raw.len()
        );
        assert!(
            !clean.contains("DEBUG "),
            "no DEBUG row may survive into the classified text"
        );
        assert!(
            clean.contains("No solution found when resolving dependencies"),
            "uv's actual error must survive stripping; got: {clean}"
        );
        assert!(
            clean.contains("packaging==23.0") && clean.contains("packaging==26.3"),
            "the real conflict -- two exact pins for one name -- must survive"
        );
        // uv's own prose diagnostics are not log rows and are kept.
        assert!(clean.contains("warning: The `if-necessary-or-explicit`"));

        // 2. The classifier's verdict flips, which is the defect and the fix.
        assert!(
            !crate::installer::is_platform_tag_conflict(raw),
            "the classifier must not be satisfiable by the child's DEBUG rows: this text \
             carries `Unknown platform tag in wheel tag: win_ia64` and {} manylinux \
             mentions, and the loose (\"platform tag\" AND \"manylinux\") disjunct \
             accepted it",
            raw.matches("manylinux").count()
        );
        assert!(
            !crate::installer::is_platform_tag_conflict(&clean),
            "the CLEAN text is a version conflict, not a platform-tag rejection"
        );
    }

    /// p6h (ii): a genuine platform-tag rejection must still be recognised --
    /// the fix must not have been "return false".
    #[test]
    fn p6h_a_real_platform_tag_rejection_is_still_recognised_through_stripping() {
        let real = "DEBUG Solving with target Python version: ==3.11.*\n\
             DEBUG Found no wheels for isaacsim\n  \
             × No solution found when resolving dependencies:\n  \
             Because isaacsim[all]==6.0.0.1 has no wheels with a matching platform \
             tag (e.g., `manylinux_2_34_x86_64`) and isaac-pack depends on \
             isaacsim[all]==6.0.0.1, we can conclude that the requirements are \
             unsatisfiable.";
        let clean = strip_child_log_lines(real);
        assert!(!clean.contains("DEBUG "));
        assert!(
            crate::installer::is_platform_tag_conflict(&clean),
            "uv's real rejection phrase must still classify after stripping"
        );
    }

    /// p6h (iii): stripping is line-oriented and must not eat the conflict
    /// body. uv draws the body with box characters and indents continuations;
    /// none of those lines carry a level token.
    #[test]
    fn p6h_stripping_keeps_every_line_that_is_not_a_level_row() {
        let text = "DEBUG a\nTRACE b\n  × No solution found\n  │ because x\n  \
                    ╰─▶ depends on y\nwarning: deprecated\nerror: boom\n\
                    DEBUGGING is not a level token\n";
        let clean = strip_child_log_lines(text);
        for kept in [
            "× No solution found",
            "│ because x",
            "╰─▶ depends on y",
            "warning: deprecated",
            "error: boom",
            "DEBUGGING is not a level token",
        ] {
            assert!(clean.contains(kept), "stripping dropped {kept:?}");
        }
        assert!(!clean.contains("DEBUG a"));
        assert!(!clean.contains("TRACE b"));
    }

    // ---- p6ab / C22-4: a transient index failure must NOT relax Pass A -----

    /// The row C22 measured, verbatim from `C22-5804122-a5.backend.log.gz`
    /// (`bundle=robogen-pack`, pid 1922394, `exit_code=2`), with the child's
    /// own DEBUG rows around it so the guard exercises the strip too.
    const C22_TRANSIENT_503_STDERR: &str = "\
DEBUG Searching for a compatible version of pybullet (>=3.2.5)
  x Failed to fetch: `https://pypi.nvidia.com/pybullet/`
  |-> Caused by: HTTP status server error (503 Service Unavailable) for url (https://pypi.nvidia.com/pybullet/)
";

    fn fake_output(code: i32, stderr: &str) -> std::process::Output {
        use std::os::unix::process::ExitStatusExt;
        std::process::Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    /// Pass A's real argument vector, so the guards assert on the flag the
    /// child actually receives rather than on a string a test invented.
    fn pass_a_args() -> Vec<String> {
        build_lock_args(
            Path::new("/tmp/p6ab-project"),
            "3.11",
            &["https://pypi.nvidia.com/simple".to_string()],
            None,
            false,
            LockRelaxations::PASS_A,
        )
    }

    fn pass_b_args() -> Vec<String> {
        build_lock_args(
            Path::new("/tmp/p6ab-project"),
            "3.11",
            &["https://pypi.nvidia.com/simple".to_string()],
            None,
            false,
            LockRelaxations::PASS_B_AUTO,
        )
    }

    /// `--prerelease <value>` as the child would read it off the argv.
    fn prerelease_flag(args: &[String]) -> Option<&str> {
        let index = args.iter().position(|a| a == "--prerelease")?;
        args.get(index + 1).map(String::as_str)
    }

    /// Drive `run_pass_a_with_transient_retry` with a scripted runner that
    /// records every argv it is handed.
    fn drive_pass_a(
        script: Vec<std::process::Output>,
    ) -> (
        Result<std::process::Output>,
        std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>,
    ) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let script = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(
            script,
        )));
        let args = pass_a_args();
        let result = {
            let seen = std::sync::Arc::clone(&seen);
            let script = std::sync::Arc::clone(&script);
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("test runtime")
                .block_on(async move {
                    run_pass_a_with_transient_retry("robogen-pack", &args, |argv| {
                        let seen = std::sync::Arc::clone(&seen);
                        let script = std::sync::Arc::clone(&script);
                        async move {
                            seen.lock().unwrap().push(argv);
                            script
                                .lock()
                                .unwrap()
                                .pop_front()
                                .context("the scripted runner ran out of outputs, which means \
                                          the loop invoked uv more times than the guard allows")
                        }
                    })
                    .await
                })
        };
        (result, seen)
    }

    /// GUARD (a). The live 503 must produce a SECOND invocation, and that
    /// invocation must still be Pass A: `--prerelease if-necessary-or-explicit`.
    #[test]
    fn a_transient_index_503_reruns_pass_a_unrelaxed() {
        let (result, seen) = drive_pass_a(vec![
            fake_output(2, C22_TRANSIENT_503_STDERR),
            fake_output(0, "Resolved 95 packages in 3.75s"),
        ]);
        let out = result.expect("a recovered transient must return the successful Pass A output");
        assert!(out.status.success());
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            2,
            "a classified transient must re-run Pass A exactly once more, not fall through",
        );
        for (n, argv) in seen.iter().enumerate() {
            assert_eq!(
                prerelease_flag(argv),
                Some(LockRelaxations::PASS_A.prerelease),
                "invocation {} must still carry Pass A's prerelease policy; a 503 on \
                 pypi.nvidia.com/pybullet is not a reason to let uv pick pydantic 2.14.0b1 \
                 (C22-4)",
                n + 1,
            );
            assert_ne!(
                prerelease_flag(argv),
                Some(LockRelaxations::PASS_B_AUTO.prerelease),
            );
        }
        assert_eq!(seen[0], seen[1], "the retry must re-run the SAME command");
    }

    /// GUARD (b). Repeated to exhaustion the closure must BAIL naming the
    /// class, and must never have invoked anything under `--prerelease allow`.
    #[test]
    fn an_exhausted_transient_bails_and_never_reaches_pass_b() {
        let (result, seen) = drive_pass_a(vec![
            fake_output(2, C22_TRANSIENT_503_STDERR),
            fake_output(2, C22_TRANSIENT_503_STDERR),
            fake_output(2, C22_TRANSIENT_503_STDERR),
        ]);
        let error = format!(
            "{:#}",
            result.expect_err("three transients in a row is no longer transient"),
        );
        assert!(
            error.contains("uv-index-http-5xx"),
            "the bail must NAME the class it exhausted on; got: {error}",
        );
        assert!(
            error.contains("robogen-pack"),
            "the bail must name the bundle; got: {error}",
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), UV_CLOSURE_TRANSIENT_ATTEMPTS);
        assert!(
            seen.iter()
                .all(|argv| prerelease_flag(argv) == Some(LockRelaxations::PASS_A.prerelease)),
            "no invocation on an exhausted transient may carry Pass B's relaxation",
        );
    }

    /// GUARD (c), NON-VACUITY. A genuine resolution conflict is not transient:
    /// the driver hands the failed output straight back so the caller escalates,
    /// and the escalation it reaches is `--prerelease allow`.
    #[test]
    fn a_real_resolution_conflict_still_reaches_pass_b() {
        assert_eq!(
            uv_closure_transient_class(SAGE_PASS_B_STDERR),
            None,
            "a classifier that refuses everything would pass guards (a) and (b) by \
             doing nothing useful",
        );
        let (result, seen) = drive_pass_a(vec![fake_output(1, SAGE_PASS_B_STDERR)]);
        let out = result.expect("a non-transient failure is Pass B's to classify, not an error here");
        assert!(!out.status.success());
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "a resolution conflict must not be retried; that just pays for it twice",
        );
        assert_eq!(
            prerelease_flag(&pass_b_args()),
            Some("allow"),
            "the escalation this failure is allowed to reach is still the relaxed one",
        );
    }

    /// GUARD (d). A transport signature that appears only INSIDE uv's conflict
    /// report is part of the report. The report slice decides, not the first
    /// substring match anywhere in the stream.
    #[test]
    fn a_transient_phrase_inside_a_conflict_report_is_not_transient() {
        let mixed = "\
DEBUG Fetching metadata for pybullet
  \u{d7} No solution found when resolving dependencies:
  |-> Because sage-pack depends on retry-on-503-Service-Unavailable and the
      HTTP status server error (503 Service Unavailable) shim is unsatisfiable,
      we can conclude that your project's requirements are unsatisfiable.
";
        let (prelude, report) = uv_conflict_report(mixed);
        assert!(
            report.contains("No solution found") && !prelude.contains("No solution found"),
            "the fixture must actually contain uv's report marker AND the one anchor must \
             put the report on the report side of the split",
        );
        assert_eq!(
            uv_closure_transient_class(mixed),
            None,
            "the 503 text here is quoted by uv's own conflict report; retrying it three \
             times would burn a full resolve per attempt and then bail on a conflict that \
             was never going to clear",
        );
        // ... and the SAME phrase ahead of the report still classifies, so the
        // slice is what changed the answer and not the phrase.
        let before = format!("  |-> Caused by: HTTP status server error (503 Service Unavailable) for url (https://pypi.nvidia.com/pybullet/)\n{mixed}");
        assert_eq!(
            uv_closure_transient_class(&before),
            Some("uv-index-http-5xx"),
        );
    }

    /// The classifier must still own p5t's classes rather than re-deriving
    /// them: one owner for the signatures both uv paths can hit.
    #[test]
    fn the_closure_classifier_delegates_to_the_source_build_class_list() {
        let hardlink_race = "error: Failed to install: pybullet-3.2.5-cp311.whl\n  \
                             Caused by: failed to hardlink file from /cache/builds-v0/x \
                             to /cache/wheels/x: No such file or directory (os error 2)\n";
        assert_eq!(
            crate::source_build::uv_transient_failure_class(hardlink_race),
            Some("uv-cache-hardlink-race"),
        );
        assert_eq!(
            uv_closure_transient_class(hardlink_race),
            Some("uv-cache-hardlink-race"),
        );
    }

}
