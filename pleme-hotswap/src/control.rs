use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex};

use crate::live::{
    Builder, Fields, Generation, Machine, Outcome, RegisterError, ReloadClass, Snapshot,
};

pub const SEALED: [&str; 6] = [
    "credential",
    "approval",
    "destroy",
    "replace",
    "capability",
    "security_policy",
];

pub const TIERS: [&str; 3] = ["value", "rule", "program"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    Value,
    Rule,
    Program,
}

impl Tier {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Value => "value",
            Self::Rule => "rule",
            Self::Program => "program",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "value" => Some(Self::Value),
            "rule" => Some(Self::Rule),
            "program" => Some(Self::Program),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Ceiling {
    Range(f64, f64),
    OneOf(Vec<String>),
}

impl Ceiling {
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let t = text.trim();
        if t.is_empty() {
            return None;
        }
        if let Some((lo, hi)) = t.split_once("..")
            && let (Ok(a), Ok(b)) = (lo.trim().parse::<f64>(), hi.trim().parse::<f64>())
        {
            return (a <= b).then_some(Self::Range(a, b));
        }
        Some(Self::OneOf(
            t.split('|').map(|s| s.trim().to_owned()).collect(),
        ))
    }

    pub fn admits(&self, value: &str) -> Result<(), String> {
        match self {
            Self::Range(lo, hi) => match value.trim().parse::<f64>() {
                Ok(v) if v >= *lo && v <= *hi => Ok(()),
                Ok(v) => Err(format!("{v} is outside {lo}..{hi}")),
                Err(_) => Err(format!("{value} is not a number")),
            },
            Self::OneOf(set) => {
                if set.iter().any(|s| s == value) {
                    Ok(())
                } else {
                    Err(format!("{value} is not one of {}", set.join("|")))
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ControlSpec {
    pub name: String,
    pub path: String,
    pub tier: String,
    pub kind: String,
    pub agent: bool,
    pub ceiling: Option<String>,
    pub revert_signal: Option<String>,
    pub shadow: bool,
    pub shadow_samples: u32,
    pub harness: Option<String>,
    pub catalog: Option<String>,
    pub sandbox: Option<String>,
}

impl ControlSpec {
    #[must_use]
    pub fn new(name: &str, tier: Tier, kind: &str) -> Self {
        Self {
            name: name.to_owned(),
            path: name.to_owned(),
            tier: tier.as_str().to_owned(),
            kind: kind.to_owned(),
            shadow_samples: 3,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn path(mut self, path: &str) -> Self {
        path.clone_into(&mut self.path);
        self
    }

    #[must_use]
    pub fn agent(mut self) -> Self {
        self.agent = true;
        self
    }

    #[must_use]
    pub fn ceiling(mut self, c: &str) -> Self {
        self.ceiling = Some(c.to_owned());
        self
    }

    #[must_use]
    pub fn revert_signal(mut self, s: &str) -> Self {
        self.revert_signal = Some(s.to_owned());
        self
    }

    #[must_use]
    pub fn shadow(mut self, samples: u32) -> Self {
        self.shadow = true;
        self.shadow_samples = samples;
        self
    }

    #[must_use]
    pub fn program(mut self, harness: &str, catalog: &str, sandbox: &str) -> Self {
        self.harness = Some(harness.to_owned());
        self.catalog = Some(catalog.to_owned());
        self.sandbox = Some(sandbox.to_owned());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Grant {
    pub principal: String,
    pub signed_by: String,
    pub controls: Vec<String>,
}

impl Grant {
    #[must_use]
    pub fn new(principal: &str, signed_by: &str, controls: &[&str]) -> Self {
        Self {
            principal: principal.to_owned(),
            signed_by: signed_by.to_owned(),
            controls: controls.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Op {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    In,
}

impl Op {
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "lt" => Some(Self::Lt),
            "le" => Some(Self::Le),
            "gt" => Some(Self::Gt),
            "ge" => Some(Self::Ge),
            "eq" => Some(Self::Eq),
            "ne" => Some(Self::Ne),
            "in" => Some(Self::In),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lt => "lt",
            Self::Le => "le",
            Self::Gt => "gt",
            Self::Ge => "ge",
            Self::Eq => "eq",
            Self::Ne => "ne",
            Self::In => "in",
        }
    }
}

type Predicate = Arc<dyn Fn(&Fields) -> Result<(), String> + Send + Sync>;

#[derive(Clone)]
pub struct Check {
    pub name: String,
    pub on_candidate: bool,
    pub on_live: bool,
    pred: Predicate,
}

impl fmt::Debug for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Check")
            .field("name", &self.name)
            .field("on_candidate", &self.on_candidate)
            .field("on_live", &self.on_live)
            .finish_non_exhaustive()
    }
}

#[must_use]
pub fn holds(fields: &Fields, path: &str, op: Op, want: &str) -> bool {
    let Some(got) = fields.get(path) else {
        return false;
    };
    let num = || match (got.trim().parse::<f64>(), want.trim().parse::<f64>()) {
        (Ok(a), Ok(b)) => Some((a, b)),
        _ => None,
    };
    match op {
        Op::Eq => got == want,
        Op::Ne => got != want,
        Op::In => want.split('|').any(|w| w == got),
        Op::Lt => num().is_some_and(|(a, b)| a < b),
        Op::Le => num().is_some_and(|(a, b)| a <= b),
        Op::Gt => num().is_some_and(|(a, b)| a > b),
        Op::Ge => num().is_some_and(|(a, b)| a >= b),
    }
}

impl Check {
    pub fn new<F>(name: &str, on_candidate: bool, on_live: bool, f: F) -> Self
    where
        F: Fn(&Fields) -> Result<(), String> + Send + Sync + 'static,
    {
        Self {
            name: name.to_owned(),
            on_candidate,
            on_live,
            pred: Arc::new(f),
        }
    }

    #[must_use]
    pub fn field(
        name: &str,
        on_candidate: bool,
        on_live: bool,
        path: &str,
        op: Op,
        value: &str,
    ) -> Self {
        let (p, v) = (path.to_owned(), value.to_owned());
        Self::new(name, on_candidate, on_live, move |f: &Fields| {
            if holds(f, &p, op, &v) {
                Ok(())
            } else {
                Err(format!(
                    "{p} {} {v} does not hold (got {})",
                    op.as_str(),
                    f.get(&p).map_or("nothing", String::as_str)
                ))
            }
        })
    }

    pub fn eval(&self, fields: &Fields) -> Result<(), String> {
        (self.pred)(fields)
    }

    #[must_use]
    pub fn on(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.on_candidate {
            out.push("candidate");
        }
        if self.on_live {
            out.push("live");
        }
        out
    }
}

#[derive(Debug, Clone, Default)]
pub struct SurfaceSpec {
    pub controls: Vec<ControlSpec>,
    pub capabilities: Vec<Grant>,
    pub checks: Vec<Check>,
    pub kill_switch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CatalogEntry {
    pub id: String,
    pub reviewed: bool,
    pub harness: bool,
    pub sandbox: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Verb {
    Set,
    Propose,
    Promote,
    Install,
    Kill,
    Revive,
}

impl Verb {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Propose => "propose",
            Self::Promote => "promote",
            Self::Install => "install",
            Self::Kill => "kill",
            Self::Revive => "revive",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "set" => Some(Self::Set),
            "propose" => Some(Self::Propose),
            "promote" => Some(Self::Promote),
            "install" => Some(Self::Install),
            "kill" => Some(Self::Kill),
            "revive" => Some(Self::Revive),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub actor: String,
    pub verb: Verb,
    pub control: String,
    pub value: String,
    pub nonce: u64,
    pub signature: Option<String>,
}

impl Action {
    #[must_use]
    pub fn new(actor: &str, verb: Verb, control: &str, value: &str, nonce: u64) -> Self {
        Self {
            actor: actor.to_owned(),
            verb,
            control: control.to_owned(),
            value: value.to_owned(),
            nonce,
            signature: None,
        }
    }

    #[must_use]
    pub fn signed(mut self, signature: &str) -> Self {
        self.signature = Some(signature.to_owned());
        self
    }

    #[must_use]
    pub fn message(&self) -> String {
        format!(
            "{}\n{}\n{}\n{}\n{}",
            self.actor,
            self.verb.as_str(),
            self.control,
            self.value,
            self.nonce
        )
    }
}

pub trait Verifier: Send + Sync {
    fn verify(&self, actor: &str, message: &str, signature: &str) -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Gate {
    Identity,
    Replay,
    Kill,
    Control,
    Capability,
    Tier,
    Ceiling,
    Shadow,
    Catalog,
    Harness,
    Sandbox,
    Kensa,
    Prepare,
    LiveCheck,
    Signal,
}

impl Gate {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Replay => "replay",
            Self::Kill => "kill",
            Self::Control => "control",
            Self::Capability => "capability",
            Self::Tier => "tier",
            Self::Ceiling => "ceiling",
            Self::Shadow => "shadow",
            Self::Catalog => "catalog",
            Self::Harness => "harness",
            Self::Sandbox => "sandbox",
            Self::Kensa => "kensa",
            Self::Prepare => "prepare",
            Self::LiveCheck => "live_check",
            Self::Signal => "signal",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Committed,
    Shadowed,
    Refused,
    Reverted,
    Unchanged,
    Killed,
    Revived,
}

impl Kind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::Shadowed => "shadowed",
            Self::Refused => "refused",
            Self::Reverted => "reverted",
            Self::Unchanged => "unchanged",
            Self::Killed => "killed",
            Self::Revived => "revived",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub seq: u64,
    pub generation: u64,
    pub actor: String,
    pub verb: String,
    pub control: String,
    pub value: String,
    pub kind: Kind,
    pub gate: Option<Gate>,
    pub reason: String,
    pub page: bool,
}

impl Receipt {
    #[must_use]
    pub fn line(&self) -> String {
        format!(
            "{} g={} {} {} {}={} {}{}{}",
            self.seq,
            self.generation,
            self.actor,
            self.verb,
            self.control,
            self.value,
            self.kind.as_str(),
            self.gate
                .map(|g| format!(" at {}", g.as_str()))
                .unwrap_or_default(),
            if self.page { " page" } else { "" }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Refusal {
    pub entry: String,
    pub why: String,
}

impl Refusal {
    fn new(entry: String, why: &str) -> Self {
        Self {
            entry,
            why: why.to_owned(),
        }
    }
}

#[derive(Debug, Clone)]
struct Control {
    spec: ControlSpec,
    tier: Tier,
    ceiling: Option<Ceiling>,
}

#[derive(Debug, Clone)]
struct Shadow {
    value: String,
    samples: u32,
    diverged: bool,
}

struct Inner<S> {
    killed_all: bool,
    killed: BTreeSet<String>,
    nonces: BTreeMap<String, u64>,
    shadows: BTreeMap<String, Shadow>,
    good: Arc<Generation<S>>,
    since_good: Vec<String>,
    receipts: Vec<Receipt>,
}

type Apply<S> = Box<dyn Fn(&S, &str, &str) -> Result<S, String> + Send + Sync>;
type Sink = Box<dyn Fn(&Receipt) + Send + Sync>;
type OnCommit<S> = Box<dyn Fn(&S) + Send + Sync>;

pub struct Controller<S> {
    machine: Arc<Machine<S>>,
    controls: Vec<Control>,
    grants: Vec<Grant>,
    checks: Arc<Vec<Check>>,
    kill_switch: Option<String>,
    agent_writes: Option<String>,
    catalog: BTreeMap<String, CatalogEntry>,
    verifier: Box<dyn Verifier>,
    apply: Apply<S>,
    sink: Option<Sink>,
    on_commit: Option<OnCommit<S>>,
    inner: Mutex<Inner<S>>,
}

#[must_use]
pub fn is_live(class: ReloadClass) -> bool {
    matches!(class, ReloadClass::Hot | ReloadClass::Rebind)
}

fn nonempty(o: Option<&String>) -> bool {
    o.is_some_and(|s| !s.trim().is_empty())
}

fn admit_control(spec: &ControlSpec, refusals: &mut Vec<Refusal>) -> Option<Control> {
    let entry = format!("control/{}", spec.name);
    let Some(tier) = Tier::parse(&spec.tier) else {
        refusals.push(Refusal::new(entry, "tier"));
        return None;
    };
    let mut spec = spec.clone();
    if spec.agent {
        let mut why: Vec<&str> = Vec::new();
        if SEALED.contains(&spec.kind.as_str()) {
            why.push("sealed");
        }
        match tier {
            Tier::Value => {
                if spec.ceiling.as_deref().and_then(Ceiling::parse).is_none() {
                    why.push("ceiling");
                }
                if !nonempty(spec.revert_signal.as_ref()) {
                    why.push("revert_signal");
                }
            }
            Tier::Rule => {
                if !spec.shadow {
                    why.push("shadow");
                }
                if !nonempty(spec.revert_signal.as_ref()) {
                    why.push("revert_signal");
                }
            }
            Tier::Program => {
                if !nonempty(spec.harness.as_ref()) {
                    why.push("harness");
                }
                if !nonempty(spec.catalog.as_ref()) {
                    why.push("catalog");
                }
                if !nonempty(spec.sandbox.as_ref()) {
                    why.push("sandbox");
                }
            }
        }
        if !why.is_empty() {
            for w in why {
                refusals.push(Refusal::new(entry.clone(), w));
            }
            spec.agent = false;
        }
    }
    let ceiling = spec.ceiling.as_deref().and_then(Ceiling::parse);
    Some(Control {
        spec,
        tier,
        ceiling,
    })
}

impl<S: Snapshot + Clone> Controller<S> {
    #[allow(clippy::too_many_arguments)]
    pub fn build<V, A>(
        builder: Builder<S>,
        initial: S,
        cause: &str,
        surface: SurfaceSpec,
        catalog: Vec<CatalogEntry>,
        verifier: V,
        apply: A,
    ) -> Result<(Self, Vec<Refusal>), RegisterError>
    where
        V: Verifier + 'static,
        A: Fn(&S, &str, &str) -> Result<S, String> + Send + Sync + 'static,
    {
        let mut refusals = Vec::new();
        let mut controls: Vec<Control> = Vec::new();
        for spec in &surface.controls {
            if controls.iter().any(|c| c.spec.name == spec.name) {
                refusals.push(Refusal::new(format!("control/{}", spec.name), "duplicate"));
                continue;
            }
            if let Some(c) = admit_control(spec, &mut refusals) {
                controls.push(c);
            }
        }
        let mut grants = Vec::new();
        for g in &surface.capabilities {
            let entry = format!("capability/{}", g.principal);
            if !g.principal.starts_with("agent:") {
                refusals.push(Refusal::new(entry, "principal"));
                continue;
            }
            if g.signed_by.trim().is_empty() {
                refusals.push(Refusal::new(entry, "signed_by"));
                continue;
            }
            let mut kept = Vec::new();
            for n in &g.controls {
                if controls.iter().any(|c| &c.spec.name == n && c.spec.agent) {
                    kept.push(n.clone());
                } else {
                    refusals.push(Refusal::new(entry.clone(), &format!("grant:{n}")));
                }
            }
            grants.push(Grant {
                principal: g.principal.clone(),
                signed_by: g.signed_by.clone(),
                controls: kept,
            });
        }
        let mut agent_writes = None;
        if controls.iter().any(|c| c.spec.agent) {
            let mut why: Vec<&str> = Vec::new();
            if grants.is_empty() {
                why.push("capabilities");
            }
            if !surface.checks.iter().any(|k| k.on_candidate) {
                why.push("check:candidate");
            }
            if !surface.checks.iter().any(|k| k.on_live) {
                why.push("check:live");
            }
            if !nonempty(surface.kill_switch.as_ref()) {
                why.push("kill_switch");
            }
            for w in &why {
                refusals.push(Refusal::new("surface".to_owned(), w));
            }
            if !why.is_empty() {
                agent_writes = Some(why.join(","));
            }
        }
        let checks = Arc::new(surface.checks.clone());
        let guard = checks.clone();
        let builder = builder.validate(move |s: &S| {
            let f = s.fields();
            for k in guard.iter().filter(|k| k.on_candidate) {
                k.eval(&f).map_err(|e| format!("kensa {}: {e}", k.name))?;
            }
            Ok(())
        });
        let machine = Arc::new(builder.build(initial, cause)?);
        let good = machine.current();
        let catalog = catalog.into_iter().map(|e| (e.id.clone(), e)).collect();
        Ok((
            Self {
                machine,
                controls,
                grants,
                checks,
                kill_switch: surface.kill_switch.clone(),
                agent_writes,
                catalog,
                verifier: Box::new(verifier),
                apply: Box::new(apply),
                sink: None,
                on_commit: None,
                inner: Mutex::new(Inner {
                    killed_all: false,
                    killed: BTreeSet::new(),
                    nonces: BTreeMap::new(),
                    shadows: BTreeMap::new(),
                    good,
                    since_good: Vec::new(),
                    receipts: Vec::new(),
                }),
            },
            refusals,
        ))
    }

    #[must_use]
    pub fn sink<F>(mut self, f: F) -> Self
    where
        F: Fn(&Receipt) + Send + Sync + 'static,
    {
        self.sink = Some(Box::new(f));
        self
    }

    #[must_use]
    pub fn on_commit<F>(mut self, f: F) -> Self
    where
        F: Fn(&S) + Send + Sync + 'static,
    {
        self.on_commit = Some(Box::new(f));
        self
    }

    #[must_use]
    pub fn machine(&self) -> &Arc<Machine<S>> {
        &self.machine
    }

    #[must_use]
    pub fn agent_writes(&self) -> Result<(), String> {
        match &self.agent_writes {
            Some(w) => Err(w.clone()),
            None => Ok(()),
        }
    }

    #[must_use]
    pub fn receipts(&self) -> Vec<Receipt> {
        self.lock().receipts.clone()
    }

    #[must_use]
    pub fn attested_good(&self) -> u64 {
        self.lock().good.n
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner<S>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn control(&self, name: &str) -> Option<&Control> {
        self.controls.iter().find(|c| c.spec.name == name)
    }

    fn shown(&self, control: &str, value: &str) -> String {
        match self.control(control) {
            Some(c) if self.machine.schema().is_secret(&c.spec.path) => "<redacted>".to_owned(),
            _ => value.to_owned(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        inner: &mut Inner<S>,
        generation: u64,
        actor: &str,
        verb: &str,
        control: &str,
        value: &str,
        kind: Kind,
        gate: Option<Gate>,
        reason: String,
        page: bool,
    ) -> Receipt {
        let r = Receipt {
            seq: inner.receipts.len() as u64 + 1,
            generation,
            actor: actor.to_owned(),
            verb: verb.to_owned(),
            control: control.to_owned(),
            value: self.shown(control, value),
            kind,
            gate,
            reason,
            page,
        };
        inner.receipts.push(r.clone());
        if let Some(s) = &self.sink {
            s(&r);
        }
        r
    }

    fn refuse(&self, inner: &mut Inner<S>, a: &Action, gate: Gate, reason: String) -> Receipt {
        let g = self.machine.generation();
        self.record(
            inner,
            g,
            &a.actor,
            a.verb.as_str(),
            &a.control,
            &a.value,
            Kind::Refused,
            Some(gate),
            reason,
            false,
        )
    }

    fn killed_by_config(&self) -> bool {
        let Some(k) = &self.kill_switch else {
            return false;
        };
        self.machine
            .current()
            .snapshot
            .fields()
            .get(k)
            .is_some_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "false" | "off" | "0" | "no"
                )
            })
    }

    #[must_use]
    pub fn killed(&self, actor: &str) -> bool {
        let inner = self.lock();
        inner.killed_all || inner.killed.contains(actor) || self.killed_by_config()
    }

    pub fn act(&self, a: &Action) -> Receipt {
        let mut inner = self.lock();
        let is_agent = a.actor.starts_with("agent:");
        let is_operator = a.actor.starts_with("operator:");
        if !is_agent && !is_operator {
            return self.refuse(
                &mut inner,
                a,
                Gate::Identity,
                "a principal is agent:<name> or operator:<name>".to_owned(),
            );
        }
        let Some(sig) = a.signature.as_deref().filter(|s| !s.is_empty()) else {
            return self.refuse(
                &mut inner,
                a,
                Gate::Identity,
                "an anonymous action is refused".to_owned(),
            );
        };
        if !self.verifier.verify(&a.actor, &a.message(), sig) {
            return self.refuse(
                &mut inner,
                a,
                Gate::Identity,
                format!("the signature does not verify for {}", a.actor),
            );
        }
        if inner.nonces.get(&a.actor).is_some_and(|&n| a.nonce <= n) {
            return self.refuse(
                &mut inner,
                a,
                Gate::Replay,
                format!("nonce {} is not past the last one seen", a.nonce),
            );
        }
        inner.nonces.insert(a.actor.clone(), a.nonce);
        match a.verb {
            Verb::Kill => return self.kill(&mut inner, a),
            Verb::Revive => return self.revive(&mut inner, a, is_operator),
            _ => {}
        }
        if is_agent
            && (inner.killed_all || inner.killed.contains(&a.actor) || self.killed_by_config())
        {
            return self.refuse(
                &mut inner,
                a,
                Gate::Kill,
                "agent writes are switched off".to_owned(),
            );
        }
        let Some(c) = self.control(&a.control).cloned() else {
            return self.refuse(
                &mut inner,
                a,
                Gate::Control,
                format!("{} is not a declared control", a.control),
            );
        };
        if is_agent {
            if let Some(w) = &self.agent_writes {
                return self.refuse(
                    &mut inner,
                    a,
                    Gate::Capability,
                    format!("the surface refuses agent writes: {w}"),
                );
            }
            let granted = c.spec.agent
                && self
                    .grants
                    .iter()
                    .any(|g| g.principal == a.actor && g.controls.contains(&c.spec.name));
            if !granted {
                return self.refuse(
                    &mut inner,
                    a,
                    Gate::Capability,
                    format!("{} holds no grant for {}", a.actor, c.spec.name),
                );
            }
            let fits = matches!(
                (c.tier, a.verb),
                (Tier::Value, Verb::Set)
                    | (Tier::Rule, Verb::Propose | Verb::Promote)
                    | (Tier::Program, Verb::Install)
            );
            if !fits {
                return self.refuse(
                    &mut inner,
                    a,
                    Gate::Tier,
                    format!(
                        "an agent writes a {} control by {}",
                        c.tier.as_str(),
                        match c.tier {
                            Tier::Value => "set",
                            Tier::Rule => "propose, then promote",
                            Tier::Program => "install",
                        }
                    ),
                );
            }
            if c.tier == Tier::Value
                && let Some(ceil) = &c.ceiling
                && let Err(e) = ceil.admits(&a.value)
            {
                return self.refuse(&mut inner, a, Gate::Ceiling, e);
            }
        } else {
            let fits = matches!(
                (c.tier, a.verb),
                (_, Verb::Set)
                    | (Tier::Rule, Verb::Propose | Verb::Promote)
                    | (Tier::Program, Verb::Install)
            );
            if !fits {
                return self.refuse(
                    &mut inner,
                    a,
                    Gate::Tier,
                    format!(
                        "{} does not apply to a {} control",
                        a.verb.as_str(),
                        c.tier.as_str()
                    ),
                );
            }
        }
        if a.verb == Verb::Install && a.value != "off" {
            match self.catalog.get(&a.value) {
                None => {
                    return self.refuse(
                        &mut inner,
                        a,
                        Gate::Catalog,
                        format!("{} is not in the catalog", a.value),
                    );
                }
                Some(e) if !e.reviewed => {
                    return self.refuse(
                        &mut inner,
                        a,
                        Gate::Catalog,
                        format!("{} is not reviewed", e.id),
                    );
                }
                Some(e) if !e.harness => {
                    return self.refuse(
                        &mut inner,
                        a,
                        Gate::Harness,
                        format!("{} has not passed the harness", e.id),
                    );
                }
                Some(e) => {
                    let allowed: BTreeSet<&str> = c
                        .spec
                        .sandbox
                        .as_deref()
                        .unwrap_or("")
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .collect();
                    let extra: Vec<&str> = e
                        .sandbox
                        .iter()
                        .map(String::as_str)
                        .filter(|s| !allowed.contains(s))
                        .collect();
                    if !extra.is_empty() {
                        return self.refuse(
                            &mut inner,
                            a,
                            Gate::Sandbox,
                            format!("{} asks for {} beyond the sandbox", e.id, extra.join(",")),
                        );
                    }
                }
            }
        }
        if a.verb == Verb::Promote {
            match inner.shadows.get(&c.spec.name) {
                None => {
                    return self.refuse(
                        &mut inner,
                        a,
                        Gate::Shadow,
                        "nothing is in shadow".to_owned(),
                    );
                }
                Some(s) if s.value != a.value => {
                    return self.refuse(
                        &mut inner,
                        a,
                        Gate::Shadow,
                        "the promoted value is not the one in shadow".to_owned(),
                    );
                }
                Some(s) if s.diverged => {
                    inner.shadows.remove(&c.spec.name);
                    return self.refuse(
                        &mut inner,
                        a,
                        Gate::Shadow,
                        "the shadow diverged".to_owned(),
                    );
                }
                Some(s) if s.samples < c.spec.shadow_samples => {
                    let reason = format!(
                        "the shadow has {} of {} samples",
                        s.samples, c.spec.shadow_samples
                    );
                    return self.refuse(&mut inner, a, Gate::Shadow, reason);
                }
                Some(_) => {}
            }
        }
        let current = self.machine.current();
        let candidate = match (self.apply)(&current.snapshot, &c.spec.path, &a.value) {
            Ok(s) => s,
            Err(e) => return self.refuse(&mut inner, a, Gate::Prepare, e),
        };
        let fields = candidate.fields();
        for k in self.checks.iter().filter(|k| k.on_candidate) {
            if let Err(e) = k.eval(&fields) {
                return self.refuse(&mut inner, a, Gate::Kensa, format!("{}: {e}", k.name));
            }
        }
        if a.verb == Verb::Propose {
            return match self.machine.dry_run(candidate) {
                Outcome::Refused { reason, .. } => {
                    self.refuse(&mut inner, a, Gate::Prepare, reason)
                }
                _ => {
                    inner.shadows.insert(
                        c.spec.name.clone(),
                        Shadow {
                            value: a.value.clone(),
                            samples: 0,
                            diverged: false,
                        },
                    );
                    self.record(
                        &mut inner,
                        current.n,
                        &a.actor,
                        a.verb.as_str(),
                        &a.control,
                        &a.value,
                        Kind::Shadowed,
                        None,
                        String::new(),
                        false,
                    )
                }
            };
        }
        let committed_value = candidate.clone();
        match self.machine.submit(candidate, &a.actor) {
            Outcome::Committed(plan) => {
                if a.verb == Verb::Promote {
                    inner.shadows.remove(&c.spec.name);
                }
                if is_agent {
                    inner.since_good.push(c.spec.name.clone());
                }
                if let Some(f) = &self.on_commit {
                    f(&committed_value);
                }
                self.record(
                    &mut inner,
                    plan.generation,
                    &a.actor,
                    a.verb.as_str(),
                    &a.control,
                    &a.value,
                    Kind::Committed,
                    None,
                    String::new(),
                    false,
                )
            }
            Outcome::Unchanged { generation } => self.record(
                &mut inner,
                generation,
                &a.actor,
                a.verb.as_str(),
                &a.control,
                &a.value,
                Kind::Unchanged,
                None,
                String::new(),
                false,
            ),
            Outcome::Refused { reason, .. } => self.refuse(&mut inner, a, Gate::Prepare, reason),
            Outcome::DryRun(_) => self.refuse(&mut inner, a, Gate::Prepare, "dry run".to_owned()),
        }
    }

    fn kill(&self, inner: &mut Inner<S>, a: &Action) -> Receipt {
        let scope = a.control.as_str();
        if scope == "all" {
            inner.killed_all = true;
        } else if scope.starts_with("agent:") {
            inner.killed.insert(scope.to_owned());
        } else {
            return self.refuse(
                inner,
                a,
                Gate::Control,
                "kill takes all or agent:<name>".to_owned(),
            );
        }
        let g = self.machine.generation();
        self.record(
            inner,
            g,
            &a.actor,
            "kill",
            scope,
            &a.value,
            Kind::Killed,
            None,
            String::new(),
            false,
        )
    }

    fn revive(&self, inner: &mut Inner<S>, a: &Action, is_operator: bool) -> Receipt {
        if !is_operator {
            return self.refuse(
                inner,
                a,
                Gate::Capability,
                "only an operator turns agent writes back on".to_owned(),
            );
        }
        let scope = a.control.as_str();
        if scope == "all" {
            inner.killed_all = false;
        } else if scope.starts_with("agent:") {
            inner.killed.remove(scope);
        } else {
            return self.refuse(
                inner,
                a,
                Gate::Control,
                "revive takes all or agent:<name>".to_owned(),
            );
        }
        let g = self.machine.generation();
        self.record(
            inner,
            g,
            &a.actor,
            "revive",
            scope,
            &a.value,
            Kind::Revived,
            None,
            String::new(),
            false,
        )
    }

    pub fn observe(&self, control: &str, ok: bool) -> Result<u32, String> {
        let mut inner = self.lock();
        let Some(s) = inner.shadows.get_mut(control) else {
            return Err(format!("{control} has nothing in shadow"));
        };
        s.samples += 1;
        if !ok {
            s.diverged = true;
        }
        Ok(s.samples)
    }

    fn revert(&self, inner: &mut Inner<S>, why: &str, gate: Gate, control: &str) -> Receipt {
        let good = inner.good.clone();
        let current = self.machine.current();
        if good.n == current.n {
            return self.record(
                inner,
                current.n,
                "system",
                "revert",
                control,
                "",
                Kind::Refused,
                Some(gate),
                format!("{why}; no attested-good generation to revert to"),
                true,
            );
        }
        let snapshot = S::clone(&good.snapshot);
        let back = snapshot.clone();
        match self
            .machine
            .submit(snapshot, &format!("revert:{}:{why}", gate.as_str()))
        {
            Outcome::Committed(plan) => {
                inner.since_good.clear();
                inner.good = self.machine.current();
                if let Some(f) = &self.on_commit {
                    f(&back);
                }
                self.record(
                    inner,
                    plan.generation,
                    "system",
                    "revert",
                    control,
                    &good.n.to_string(),
                    Kind::Reverted,
                    Some(gate),
                    why.to_owned(),
                    true,
                )
            }
            Outcome::Unchanged { generation } => {
                inner.since_good.clear();
                inner.good = self.machine.current();
                self.record(
                    inner,
                    generation,
                    "system",
                    "revert",
                    control,
                    &good.n.to_string(),
                    Kind::Unchanged,
                    Some(gate),
                    why.to_owned(),
                    true,
                )
            }
            other => self.record(
                inner,
                current.n,
                "system",
                "revert",
                control,
                &good.n.to_string(),
                Kind::Refused,
                Some(gate),
                format!("{why}; the revert was refused: {other:?}"),
                true,
            ),
        }
    }

    pub fn tick(&self) -> Option<Receipt> {
        let mut inner = self.lock();
        let current = self.machine.current();
        let fields = current.snapshot.fields();
        for k in self.checks.iter().filter(|k| k.on_live) {
            if let Err(e) = k.eval(&fields) {
                let why = format!("{}: {e}", k.name);
                return Some(self.revert(&mut inner, &why, Gate::LiveCheck, &k.name));
            }
        }
        inner.good = current;
        inner.since_good.clear();
        None
    }

    pub fn signal(&self, name: &str) -> Option<Receipt> {
        let mut inner = self.lock();
        let hit = inner.since_good.iter().any(|n| {
            self.control(n)
                .and_then(|c| c.spec.revert_signal.as_deref())
                == Some(name)
        });
        if !hit {
            return None;
        }
        Some(self.revert(&mut inner, name, Gate::Signal, name))
    }

    #[must_use]
    pub fn declaration(&self) -> Declaration {
        let schema = self.machine.schema();
        Declaration {
            controls: self
                .controls
                .iter()
                .map(|c| DeclaredControl {
                    name: c.spec.name.clone(),
                    tier: c.tier.as_str().to_owned(),
                    kind: c.spec.kind.clone(),
                    live: is_live(schema.class_of(&c.spec.path)),
                    agent: c.spec.agent,
                    ceiling: c.spec.ceiling.clone(),
                    revert_signal: c.spec.revert_signal.clone(),
                    shadow: (c.tier == Tier::Rule).then_some(c.spec.shadow),
                    harness: c.spec.harness.clone(),
                    catalog: c.spec.catalog.clone(),
                    sandbox: c.spec.sandbox.clone(),
                })
                .collect(),
            capabilities: self.grants.clone(),
            checks: self
                .checks
                .iter()
                .map(|k| {
                    (
                        k.name.clone(),
                        k.on().iter().map(|s| (*s).to_owned()).collect(),
                    )
                })
                .collect(),
            kill_switch: self.kill_switch.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredControl {
    pub name: String,
    pub tier: String,
    pub kind: String,
    pub live: bool,
    pub agent: bool,
    pub ceiling: Option<String>,
    pub revert_signal: Option<String>,
    pub shadow: Option<bool>,
    pub harness: Option<String>,
    pub catalog: Option<String>,
    pub sandbox: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declaration {
    pub controls: Vec<DeclaredControl>,
    pub capabilities: Vec<Grant>,
    pub checks: Vec<(String, Vec<String>)>,
    pub kill_switch: Option<String>,
}

#[must_use]
pub fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_list(items: &[String]) -> String {
    format!(
        "[{}]",
        items
            .iter()
            .map(|s| json_string(s))
            .collect::<Vec<_>>()
            .join(",")
    )
}

impl Declaration {
    #[must_use]
    pub fn gaps(&self) -> Vec<String> {
        self.controls
            .iter()
            .filter(|c| !c.live)
            .map(|c| format!("control/{}", c.name))
            .collect()
    }

    #[must_use]
    pub fn to_json(&self) -> String {
        let controls: Vec<String> = self
            .controls
            .iter()
            .map(|c| {
                let mut f = vec![
                    format!("\"name\":{}", json_string(&c.name)),
                    format!("\"tier\":{}", json_string(&c.tier)),
                    format!("\"kind\":{}", json_string(&c.kind)),
                    format!("\"live\":{}", c.live),
                    format!("\"agent\":{}", c.agent),
                ];
                for (k, v) in [
                    ("ceiling", &c.ceiling),
                    ("revert_signal", &c.revert_signal),
                    ("harness", &c.harness),
                    ("catalog", &c.catalog),
                    ("sandbox", &c.sandbox),
                ] {
                    if let Some(v) = v {
                        f.push(format!("\"{k}\":{}", json_string(v)));
                    }
                }
                if let Some(s) = c.shadow {
                    f.push(format!("\"shadow\":{s}"));
                }
                format!("{{{}}}", f.join(","))
            })
            .collect();
        let caps: Vec<String> = self
            .capabilities
            .iter()
            .map(|g| {
                format!(
                    "{{\"principal\":{},\"signed_by\":{},\"controls\":{}}}",
                    json_string(&g.principal),
                    json_string(&g.signed_by),
                    json_list(&g.controls)
                )
            })
            .collect();
        let checks: Vec<String> = self
            .checks
            .iter()
            .map(|(n, on)| format!("{{\"name\":{},\"on\":{}}}", json_string(n), json_list(on)))
            .collect();
        let mut out = format!(
            "{{\"controls\":[{}],\"capabilities\":[{}],\"checks\":[{}]",
            controls.join(","),
            caps.join(","),
            checks.join(",")
        );
        if let Some(k) = &self.kill_switch {
            out.push_str(&format!(",\"kill_switch\":{}", json_string(k)));
        }
        out.push('}');
        out
    }
}

#[must_use]
pub fn set_field(fields: &Fields, path: &str, value: &str) -> Fields {
    let mut f = fields.clone();
    f.insert(path.to_owned(), value.to_owned());
    f
}
