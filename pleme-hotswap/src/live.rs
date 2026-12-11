use std::any::Any;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use crate::HotSwapClass;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReloadClass {
    Hot,
    Rebind,
    Restart,
    Process,
}

impl ReloadClass {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hot => "hot",
            Self::Rebind => "rebind",
            Self::Restart => "restart",
            Self::Process => "process",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "hot" => Some(Self::Hot),
            "rebind" => Some(Self::Rebind),
            "restart" => Some(Self::Restart),
            "process" => Some(Self::Process),
            _ => None,
        }
    }
}

impl From<HotSwapClass> for ReloadClass {
    fn from(c: HotSwapClass) -> Self {
        match c {
            HotSwapClass::Free => Self::Hot,
            HotSwapClass::RequiresRestart { .. } => Self::Process,
        }
    }
}

pub type Fields = BTreeMap<String, String>;

pub trait Snapshot: Send + Sync + 'static {
    fn fields(&self) -> Fields;
}

impl Snapshot for Fields {
    fn fields(&self) -> Fields {
        self.clone()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FieldRule {
    pub prefix: String,
    pub class: ReloadClass,
    pub component: Option<String>,
    pub secret: bool,
    pub hysteresis: Option<f64>,
}

impl FieldRule {
    #[must_use]
    pub fn new(prefix: &str, class: ReloadClass) -> Self {
        Self {
            prefix: prefix.to_owned(),
            class,
            component: None,
            secret: false,
            hysteresis: None,
        }
    }

    #[must_use]
    pub fn component(mut self, name: &str) -> Self {
        self.component = Some(name.to_owned());
        self
    }

    #[must_use]
    pub fn secret(mut self) -> Self {
        self.secret = true;
        self
    }

    #[must_use]
    pub fn hysteresis(mut self, band: f64) -> Self {
        self.hysteresis = Some(band);
        self
    }
}

#[must_use]
pub fn path_under(path: &str, prefix: &str) -> bool {
    prefix.is_empty()
        || path == prefix
        || (path.len() > prefix.len()
            && path.starts_with(prefix)
            && path.as_bytes()[prefix.len()] == b'.')
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Schema {
    pub rules: Vec<FieldRule>,
}

impl Schema {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn rule(mut self, r: FieldRule) -> Self {
        self.rules.push(r);
        self
    }

    #[must_use]
    pub fn rule_for(&self, path: &str) -> Option<&FieldRule> {
        self.rules
            .iter()
            .filter(|r| path_under(path, &r.prefix))
            .max_by_key(|r| r.prefix.len())
    }

    #[must_use]
    pub fn class_of(&self, path: &str) -> ReloadClass {
        self.rule_for(path).map_or(ReloadClass::Hot, |r| r.class)
    }

    #[must_use]
    pub fn component_of(&self, path: &str) -> String {
        self.rule_for(path)
            .and_then(|r| r.component.clone())
            .unwrap_or_else(|| path.split('.').next().unwrap_or(path).to_owned())
    }

    #[must_use]
    pub fn is_secret(&self, path: &str) -> bool {
        self.rule_for(path).is_some_and(|r| r.secret)
    }

    #[must_use]
    pub fn within_band(&self, path: &str, from: &str, to: &str) -> bool {
        let Some(band) = self.rule_for(path).and_then(|r| r.hysteresis) else {
            return false;
        };
        match (from.parse::<f64>(), to.parse::<f64>()) {
            (Ok(a), Ok(b)) => (a - b).abs() < band,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Effect {
    Rebind { component: String },
    Restart { component: String },
    Process { reason: String },
    Intent { kind: String, payload: String },
}

impl fmt::Display for Effect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rebind { component } => write!(f, "rebind:{component}"),
            Self::Restart { component } => write!(f, "restart:{component}"),
            Self::Process { reason } => write!(f, "process:{reason}"),
            Self::Intent { kind, payload } => write!(f, "intent:{kind}:{payload}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EffectKey {
    pub generation: u64,
    pub subscriber: String,
    pub ordinal: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keyed {
    pub key: EffectKey,
    pub effect: Effect,
}

impl fmt::Display for Keyed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}/{}/{}:{}",
            self.key.generation, self.key.subscriber, self.key.ordinal, self.effect
        )
    }
}

pub trait StateValue: Any + fmt::Debug + Send + Sync {
    fn as_any(&self) -> &dyn Any;
}

impl<T: Any + fmt::Debug + Send + Sync> StateValue for T {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub type State = Arc<dyn StateValue>;

pub struct Input<'a, S> {
    pub generation: u64,
    pub snapshot: &'a S,
    pub prev: Option<&'a State>,
    pub deps: &'a BTreeMap<String, State>,
    pub changed: &'a [String],
}

impl<S> Input<'_, S> {
    #[must_use]
    pub fn prev_as<T: 'static>(&self) -> Option<&T> {
        self.prev.and_then(|s| (**s).as_any().downcast_ref::<T>())
    }

    #[must_use]
    pub fn dep_as<T: 'static>(&self, name: &str) -> Option<&T> {
        self.deps
            .get(name)
            .and_then(|s| (**s).as_any().downcast_ref::<T>())
    }
}

pub type StepResult = Result<(State, Vec<Effect>), String>;
type Step<S> = Box<dyn Fn(&Input<'_, S>) -> StepResult + Send + Sync>;

pub struct Reducer<S> {
    pub name: String,
    pub after: Vec<String>,
    pub reads: Vec<String>,
    step: Step<S>,
}

impl<S> Reducer<S> {
    pub fn new<F>(name: &str, step: F) -> Self
    where
        F: Fn(&Input<'_, S>) -> StepResult + Send + Sync + 'static,
    {
        Self {
            name: name.to_owned(),
            after: Vec::new(),
            reads: Vec::new(),
            step: Box::new(step),
        }
    }

    #[must_use]
    pub fn after(mut self, names: &[&str]) -> Self {
        self.after = names.iter().map(|s| (*s).to_owned()).collect();
        self
    }

    #[must_use]
    pub fn reads(mut self, paths: &[&str]) -> Self {
        self.reads = paths.iter().map(|s| (*s).to_owned()).collect();
        self
    }

    fn reads_any(&self, changed: &[String]) -> bool {
        self.reads.is_empty()
            || changed
                .iter()
                .any(|c| self.reads.iter().any(|r| path_under(c, r)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterError {
    Duplicate(String),
    Unknown { reducer: String, after: String },
    Cycle(Vec<String>),
    Initial { subscriber: String, reason: String },
    Validate(String),
}

impl fmt::Display for RegisterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Duplicate(n) => write!(f, "reducer {n} is registered twice"),
            Self::Unknown { reducer, after } => {
                write!(
                    f,
                    "reducer {reducer} runs after {after}, which is not registered"
                )
            }
            Self::Cycle(c) => write!(f, "reducers form a cycle among: {}", c.join(", ")),
            Self::Initial { subscriber, reason } => {
                write!(
                    f,
                    "reducer {subscriber} refused the initial config: {reason}"
                )
            }
            Self::Validate(r) => write!(f, "the initial config is invalid: {r}"),
        }
    }
}

impl std::error::Error for RegisterError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    Validate,
    Prepare,
    Rate,
    Reentrant,
}

impl Stage {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Validate => "validate",
            Self::Prepare => "prepare",
            Self::Rate => "rate",
            Self::Reentrant => "reentrant",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub generation: u64,
    pub changed: Vec<String>,
    pub class: ReloadClass,
    pub ran: Vec<String>,
    pub effects: Vec<Keyed>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Committed(Plan),
    DryRun(Plan),
    Unchanged {
        generation: u64,
    },
    Refused {
        generation: u64,
        stage: Stage,
        subscriber: Option<String>,
        reason: String,
    },
}

impl Outcome {
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Committed(_) => "committed",
            Self::DryRun(_) => "dry_run",
            Self::Unchanged { .. } => "unchanged",
            Self::Refused { .. } => "refused",
        }
    }

    #[must_use]
    pub fn plan(&self) -> Option<&Plan> {
        match self {
            Self::Committed(p) | Self::DryRun(p) => Some(p),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub from: Option<String>,
    pub to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRecord {
    pub generation: u64,
    pub cause: String,
    pub at: std::time::SystemTime,
    pub diff: Vec<Change>,
    pub outcome: Outcome,
}

pub struct Generation<S> {
    pub n: u64,
    pub snapshot: Arc<S>,
    pub states: BTreeMap<String, State>,
    pub cause: String,
}

impl<S> Generation<S> {
    #[must_use]
    pub fn state_as<T: 'static>(&self, name: &str) -> Option<&T> {
        self.states
            .get(name)
            .and_then(|s| (**s).as_any().downcast_ref::<T>())
    }

    #[must_use]
    pub fn fingerprint(&self) -> String {
        let mut out = format!("gen={}", self.n);
        for (k, v) in &self.states {
            out.push_str(&format!(";{k}={v:?}"));
        }
        out
    }
}

type Hook<S> = Box<dyn Fn(S) -> Result<S, String> + Send + Sync>;
type Check<S> = Box<dyn Fn(&S) -> Result<(), String> + Send + Sync>;

pub struct Options {
    pub enabled: bool,
    pub prepare_budget: Option<Duration>,
    pub max_applies: Option<(usize, Duration)>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            enabled: true,
            prepare_budget: Some(Duration::from_secs(2)),
            max_applies: None,
        }
    }
}

pub struct Builder<S> {
    schema: Schema,
    reducers: Vec<Reducer<S>>,
    options: Options,
    resolve: Option<Hook<S>>,
    validate: Option<Check<S>>,
}

impl<S: Snapshot> Builder<S> {
    #[must_use]
    pub fn new(schema: Schema) -> Self {
        Self {
            schema,
            reducers: Vec::new(),
            options: Options::default(),
            resolve: None,
            validate: None,
        }
    }

    #[must_use]
    pub fn reducer(mut self, r: Reducer<S>) -> Self {
        self.reducers.push(r);
        self
    }

    #[must_use]
    pub fn enabled(mut self, on: bool) -> Self {
        self.options.enabled = on;
        self
    }

    #[must_use]
    pub fn options(mut self, o: Options) -> Self {
        self.options = o;
        self
    }

    #[must_use]
    pub fn resolve<F>(mut self, f: F) -> Self
    where
        F: Fn(S) -> Result<S, String> + Send + Sync + 'static,
    {
        self.resolve = Some(Box::new(f));
        self
    }

    #[must_use]
    pub fn validate<F>(mut self, f: F) -> Self
    where
        F: Fn(&S) -> Result<(), String> + Send + Sync + 'static,
    {
        self.validate = Some(match self.validate.take() {
            Some(prev) => Box::new(move |s: &S| prev(s).and_then(|()| f(s))),
            None => Box::new(f),
        });
        self
    }

    pub fn build(self, initial: S, cause: &str) -> Result<Machine<S>, RegisterError> {
        let order = topo_order(&self.reducers)?;
        let mut slots: Vec<Option<Reducer<S>>> = self.reducers.into_iter().map(Some).collect();
        let reducers: Vec<Reducer<S>> = order
            .iter()
            .map(|&i| slots[i].take().expect("each index appears once"))
            .collect();
        let initial = match &self.resolve {
            Some(r) => r(initial).map_err(RegisterError::Validate)?,
            None => initial,
        };
        if let Some(v) = &self.validate {
            v(&initial).map_err(RegisterError::Validate)?;
        }
        let fields = initial.fields();
        let changed: Vec<String> = fields.keys().cloned().collect();
        let mut states = BTreeMap::new();
        if self.options.enabled {
            for r in &reducers {
                let deps = deps_of(r, &states);
                let input = Input {
                    generation: 0,
                    snapshot: &initial,
                    prev: None,
                    deps: &deps,
                    changed: &changed,
                };
                match run_step(r, &input, None) {
                    Ok((s, _)) => {
                        states.insert(r.name.clone(), s);
                    }
                    Err(reason) => {
                        return Err(RegisterError::Initial {
                            subscriber: r.name.clone(),
                            reason,
                        });
                    }
                }
            }
        }
        let current = Arc::new(Generation {
            n: 0,
            snapshot: Arc::new(initial),
            states,
            cause: cause.to_owned(),
        });
        Ok(Machine {
            schema: self.schema,
            reducers,
            options: self.options,
            resolve: self.resolve,
            validate: self.validate,
            current: RwLock::new(current),
            fields: Mutex::new(fields),
            tx: Mutex::new(()),
            log: Mutex::new(Vec::new()),
            applies: Mutex::new(VecDeque::new()),
            leases: Mutex::new(Vec::new()),
        })
    }
}

fn deps_of<S>(r: &Reducer<S>, states: &BTreeMap<String, State>) -> BTreeMap<String, State> {
    r.after
        .iter()
        .filter_map(|d| states.get(d).map(|s| (d.clone(), s.clone())))
        .collect()
}

fn panic_text(p: &(dyn Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic".to_owned()
    }
}

fn run_step<S>(r: &Reducer<S>, input: &Input<'_, S>, budget: Option<Duration>) -> StepResult {
    let started = Instant::now();
    let result = catch_unwind(AssertUnwindSafe(|| (r.step)(input)))
        .unwrap_or_else(|p| Err(format!("panicked: {}", panic_text(&*p))));
    if let Some(b) = budget
        && result.is_ok()
        && started.elapsed() > b
    {
        return Err(format!("timed out: over {}ms", b.as_millis()));
    }
    result
}

fn topo_order<S>(reducers: &[Reducer<S>]) -> Result<Vec<usize>, RegisterError> {
    let mut index = BTreeMap::new();
    for (i, r) in reducers.iter().enumerate() {
        if index.insert(r.name.clone(), i).is_some() {
            return Err(RegisterError::Duplicate(r.name.clone()));
        }
    }
    let mut indegree = vec![0usize; reducers.len()];
    let mut next: Vec<Vec<usize>> = vec![Vec::new(); reducers.len()];
    for (i, r) in reducers.iter().enumerate() {
        for d in &r.after {
            let Some(&j) = index.get(d) else {
                return Err(RegisterError::Unknown {
                    reducer: r.name.clone(),
                    after: d.clone(),
                });
            };
            indegree[i] += 1;
            next[j].push(i);
        }
    }
    let mut ready: BTreeSet<(String, usize)> = reducers
        .iter()
        .enumerate()
        .filter(|(i, _)| indegree[*i] == 0)
        .map(|(i, r)| (r.name.clone(), i))
        .collect();
    let mut order = Vec::with_capacity(reducers.len());
    while let Some(first) = ready.iter().next().cloned() {
        ready.remove(&first);
        let i = first.1;
        order.push(i);
        for &k in &next[i] {
            indegree[k] -= 1;
            if indegree[k] == 0 {
                ready.insert((reducers[k].name.clone(), k));
            }
        }
    }
    if order.len() < reducers.len() {
        let mut left: Vec<String> = (0..reducers.len())
            .filter(|&i| indegree[i] > 0)
            .map(|i| reducers[i].name.clone())
            .collect();
        left.sort();
        return Err(RegisterError::Cycle(left));
    }
    Ok(order)
}

thread_local! {
    static IN_TX: Cell<bool> = const { Cell::new(false) };
}

struct TxFlag;

impl TxFlag {
    fn enter() -> Option<Self> {
        IN_TX.with(|f| {
            if f.get() {
                None
            } else {
                f.set(true);
                Some(Self)
            }
        })
    }
}

impl Drop for TxFlag {
    fn drop(&mut self) {
        IN_TX.with(|f| f.set(false));
    }
}

struct LeaseEntry<S> {
    holder: String,
    generation: u64,
    weak: Weak<Generation<S>>,
}

pub struct Machine<S> {
    schema: Schema,
    reducers: Vec<Reducer<S>>,
    options: Options,
    resolve: Option<Hook<S>>,
    validate: Option<Check<S>>,
    current: RwLock<Arc<Generation<S>>>,
    fields: Mutex<Fields>,
    tx: Mutex<()>,
    log: Mutex<Vec<LogRecord>>,
    applies: Mutex<VecDeque<Instant>>,
    leases: Mutex<Vec<LeaseEntry<S>>>,
}

pub struct Lease<S> {
    pub holder: String,
    pub generation: Arc<Generation<S>>,
    pub taken_at: Instant,
    pub max_age: Duration,
}

impl<S> Lease<S> {
    #[must_use]
    pub fn expired(&self, now: Instant) -> bool {
        now.duration_since(self.taken_at) >= self.max_age
    }
}

struct Prepared<S> {
    snapshot: S,
    fields: Fields,
    diff: Vec<Change>,
    plan: Plan,
    states: BTreeMap<String, State>,
}

impl<S: Snapshot> Machine<S> {
    #[must_use]
    pub fn current(&self) -> Arc<Generation<S>> {
        self.current
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.current().n
    }

    #[must_use]
    pub fn order(&self) -> Vec<String> {
        self.reducers.iter().map(|r| r.name.clone()).collect()
    }

    #[must_use]
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    #[must_use]
    pub fn enabled(&self) -> bool {
        self.options.enabled
    }

    #[must_use]
    pub fn log(&self) -> Vec<LogRecord> {
        self.log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn submit(&self, candidate: S, cause: &str) -> Outcome {
        self.transact(candidate, cause, Instant::now(), false)
    }

    pub fn submit_at(&self, candidate: S, cause: &str, now: Instant) -> Outcome {
        self.transact(candidate, cause, now, false)
    }

    pub fn dry_run(&self, candidate: S) -> Outcome {
        self.transact(candidate, "dry-run", Instant::now(), true)
    }

    pub fn lease(&self, holder: &str, max_age: Duration) -> Lease<S> {
        let generation = self.current();
        self.leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(LeaseEntry {
                holder: holder.to_owned(),
                generation: generation.n,
                weak: Arc::downgrade(&generation),
            });
        Lease {
            holder: holder.to_owned(),
            generation,
            taken_at: Instant::now(),
            max_age,
        }
    }

    #[must_use]
    pub fn stale(&self, lease: &Lease<S>) -> bool {
        lease.generation.n < self.generation()
    }

    #[must_use]
    pub fn oldest_live(&self) -> Option<(u64, Vec<String>)> {
        let mut leases = self
            .leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        leases.retain(|e| e.weak.strong_count() > 0);
        let oldest = leases.iter().map(|e| e.generation).min()?;
        let mut holders: Vec<String> = leases
            .iter()
            .filter(|e| e.generation == oldest)
            .map(|e| e.holder.clone())
            .collect();
        holders.sort();
        holders.dedup();
        Some((oldest, holders))
    }

    fn refuse(
        &self,
        generation: u64,
        stage: Stage,
        subscriber: Option<String>,
        reason: String,
        cause: &str,
        diff: Vec<Change>,
        record: bool,
    ) -> Outcome {
        let outcome = Outcome::Refused {
            generation,
            stage,
            subscriber,
            reason,
        };
        if record {
            self.append(generation, cause, diff, outcome.clone());
        }
        outcome
    }

    fn append(&self, generation: u64, cause: &str, diff: Vec<Change>, outcome: Outcome) {
        self.log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(LogRecord {
                generation,
                cause: cause.to_owned(),
                at: std::time::SystemTime::now(),
                diff,
                outcome,
            });
    }

    fn redact(&self, path: &str, v: Option<&String>) -> Option<String> {
        v.map(|s| {
            if self.schema.is_secret(path) {
                "<redacted>".to_owned()
            } else {
                s.clone()
            }
        })
    }

    fn transact(&self, candidate: S, cause: &str, now: Instant, dry: bool) -> Outcome {
        let Some(_flag) = TxFlag::enter() else {
            let next = self.generation() + 1;
            return Outcome::Refused {
                generation: next,
                stage: Stage::Reentrant,
                subscriber: None,
                reason: "a reducer may not submit config during a transaction".to_owned(),
            };
        };
        let _tx = self
            .tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let base = self.current();
        let next = base.n + 1;
        let record = !dry;
        let candidate = match &self.resolve {
            Some(r) => match r(candidate) {
                Ok(c) => c,
                Err(e) => {
                    return self.refuse(next, Stage::Validate, None, e, cause, Vec::new(), record);
                }
            },
            None => candidate,
        };
        if let Some(v) = &self.validate
            && let Err(e) = v(&candidate)
        {
            return self.refuse(next, Stage::Validate, None, e, cause, Vec::new(), record);
        }
        let prepared = match self.prepare(&base, candidate, next) {
            Ok(Some(p)) => p,
            Ok(None) => return Outcome::Unchanged { generation: base.n },
            Err((sub, reason, diff)) => {
                return self.refuse(next, Stage::Prepare, Some(sub), reason, cause, diff, record);
            }
        };
        if dry {
            return Outcome::DryRun(prepared.plan);
        }
        if let Some((max, window)) = self.options.max_applies {
            let mut applies = self
                .applies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while applies
                .front()
                .is_some_and(|t| now.saturating_duration_since(*t) >= window)
            {
                applies.pop_front();
            }
            if applies.len() >= max {
                drop(applies);
                return self.refuse(
                    next,
                    Stage::Rate,
                    None,
                    format!("more than {max} applies in {}ms", window.as_millis()),
                    cause,
                    prepared.diff,
                    record,
                );
            }
            applies.push_back(now);
        }
        let generation = Arc::new(Generation {
            n: next,
            snapshot: Arc::new(prepared.snapshot),
            states: prepared.states,
            cause: cause.to_owned(),
        });
        *self
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = generation;
        *self
            .fields
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = prepared.fields;
        let outcome = Outcome::Committed(prepared.plan);
        self.append(next, cause, prepared.diff, outcome.clone());
        outcome
    }

    #[allow(clippy::type_complexity)]
    fn prepare(
        &self,
        base: &Generation<S>,
        candidate: S,
        next: u64,
    ) -> Result<Option<Prepared<S>>, (String, String, Vec<Change>)> {
        let old = self
            .fields
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut new = candidate.fields();
        let mut paths: BTreeSet<String> = old.keys().cloned().collect();
        paths.extend(new.keys().cloned());
        let mut changed = Vec::new();
        let mut diff = Vec::new();
        for p in &paths {
            let (a, b) = (old.get(p), new.get(p));
            if a == b {
                continue;
            }
            if let (Some(x), Some(y)) = (a, b)
                && self.schema.within_band(p, x, y)
            {
                let held = x.clone();
                new.insert(p.clone(), held);
                continue;
            }
            changed.push(p.clone());
            diff.push(Change {
                path: p.clone(),
                from: self.redact(p, a),
                to: self.redact(p, b),
            });
        }
        if changed.is_empty() {
            return Ok(None);
        }
        let mut states = base.states.clone();
        let mut ran = Vec::new();
        let mut effects = Vec::new();
        if self.options.enabled {
            let mut moved: BTreeSet<String> = BTreeSet::new();
            for r in &self.reducers {
                let due = r.reads_any(&changed) || r.after.iter().any(|d| moved.contains(d));
                if !due {
                    continue;
                }
                let deps = deps_of(r, &states);
                let input = Input {
                    generation: next,
                    snapshot: &candidate,
                    prev: base.states.get(&r.name),
                    deps: &deps,
                    changed: &changed,
                };
                match run_step(r, &input, self.options.prepare_budget) {
                    Ok((s, fx)) => {
                        for (i, e) in fx.into_iter().enumerate() {
                            effects.push(Keyed {
                                key: EffectKey {
                                    generation: next,
                                    subscriber: r.name.clone(),
                                    ordinal: u32::try_from(i).unwrap_or(u32::MAX),
                                },
                                effect: e,
                            });
                        }
                        states.insert(r.name.clone(), s);
                        moved.insert(r.name.clone());
                        ran.push(r.name.clone());
                    }
                    Err(reason) => return Err((r.name.clone(), reason, diff)),
                }
            }
        }
        let class = changed
            .iter()
            .map(|p| self.schema.class_of(p))
            .max()
            .unwrap_or(ReloadClass::Hot);
        let mut machine_fx: BTreeSet<Effect> = BTreeSet::new();
        let mut process_fields = Vec::new();
        for p in &changed {
            match self.schema.class_of(p) {
                ReloadClass::Hot => {}
                ReloadClass::Rebind => {
                    machine_fx.insert(Effect::Rebind {
                        component: self.schema.component_of(p),
                    });
                }
                ReloadClass::Restart => {
                    machine_fx.insert(Effect::Restart {
                        component: self.schema.component_of(p),
                    });
                }
                ReloadClass::Process => process_fields.push(p.clone()),
            }
        }
        if !process_fields.is_empty() {
            machine_fx.insert(Effect::Process {
                reason: process_fields.join(","),
            });
        }
        let mut all = Vec::new();
        for (i, e) in machine_fx.into_iter().enumerate() {
            all.push(Keyed {
                key: EffectKey {
                    generation: next,
                    subscriber: "machine".to_owned(),
                    ordinal: u32::try_from(i).unwrap_or(u32::MAX),
                },
                effect: e,
            });
        }
        all.extend(effects);
        Ok(Some(Prepared {
            snapshot: candidate,
            fields: new,
            diff,
            plan: Plan {
                generation: next,
                changed,
                class,
                ran,
                effects: all,
            },
            states,
        }))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectsReport {
    pub applied: Vec<EffectKey>,
    pub skipped: Vec<EffectKey>,
    pub failed: Vec<(EffectKey, String)>,
    pub quarantined: Vec<(String, u64)>,
}

#[derive(Debug, Clone, Default)]
pub struct Effector {
    pub threshold: u32,
    outbox: Vec<Keyed>,
    done: BTreeSet<EffectKey>,
    failures: BTreeMap<String, u32>,
    quarantined: BTreeMap<String, u64>,
}

impl Effector {
    #[must_use]
    pub fn new(threshold: u32) -> Self {
        Self {
            threshold: threshold.max(1),
            ..Self::default()
        }
    }

    pub fn enqueue(&mut self, effects: &[Keyed]) {
        for e in effects {
            if !self.done.contains(&e.key) && !self.outbox.iter().any(|o| o.key == e.key) {
                self.outbox.push(e.clone());
            }
        }
    }

    #[must_use]
    pub fn pending(&self) -> &[Keyed] {
        &self.outbox
    }

    #[must_use]
    pub fn quarantined(&self) -> &BTreeMap<String, u64> {
        &self.quarantined
    }

    pub fn release(&mut self, subscriber: &str) {
        self.quarantined.remove(subscriber);
        self.failures.remove(subscriber);
    }

    pub fn drain<F>(&mut self, mut apply: F) -> EffectsReport
    where
        F: FnMut(&Keyed) -> Result<(), String>,
    {
        let mut report = EffectsReport::default();
        let mut keep = Vec::new();
        for e in std::mem::take(&mut self.outbox) {
            if self.done.contains(&e.key) {
                report.skipped.push(e.key.clone());
                continue;
            }
            if self.quarantined.contains_key(&e.key.subscriber) {
                report.skipped.push(e.key.clone());
                keep.push(e);
                continue;
            }
            let result = catch_unwind(AssertUnwindSafe(|| apply(&e)))
                .unwrap_or_else(|p| Err(format!("panicked: {}", panic_text(&*p))));
            match result {
                Ok(()) => {
                    self.done.insert(e.key.clone());
                    self.failures.remove(&e.key.subscriber);
                    report.applied.push(e.key.clone());
                }
                Err(why) => {
                    let n = self.failures.entry(e.key.subscriber.clone()).or_insert(0);
                    *n += 1;
                    if *n >= self.threshold {
                        self.quarantined
                            .insert(e.key.subscriber.clone(), e.key.generation);
                        report
                            .quarantined
                            .push((e.key.subscriber.clone(), e.key.generation));
                    }
                    report.failed.push((e.key.clone(), why));
                    keep.push(e);
                }
            }
        }
        self.outbox = keep;
        report
    }
}

#[derive(Debug, Clone)]
pub struct Coalescer<S> {
    pub window: Duration,
    latest: Option<(S, Instant)>,
}

impl<S> Coalescer<S> {
    #[must_use]
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            latest: None,
        }
    }

    pub fn offer(&mut self, candidate: S, now: Instant) {
        self.latest = Some((candidate, now));
    }

    pub fn ready(&mut self, now: Instant) -> Option<S> {
        let quiet = self
            .latest
            .as_ref()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) >= self.window);
        if quiet {
            self.latest.take().map(|(s, _)| s)
        } else {
            None
        }
    }
}

pub struct Selector<S, V> {
    pub reads: Vec<String>,
    f: Box<dyn Fn(&Generation<S>) -> V + Send + Sync>,
    last: Option<(Fields, Arc<V>)>,
}

impl<S: Snapshot, V> Selector<S, V> {
    pub fn new<F>(reads: &[&str], f: F) -> Self
    where
        F: Fn(&Generation<S>) -> V + Send + Sync + 'static,
    {
        Self {
            reads: reads.iter().map(|s| (*s).to_owned()).collect(),
            f: Box::new(f),
            last: None,
        }
    }

    pub fn select(&mut self, generation: &Generation<S>) -> (Arc<V>, bool) {
        let slice: Fields = generation
            .snapshot
            .fields()
            .into_iter()
            .filter(|(k, _)| self.reads.is_empty() || self.reads.iter().any(|r| path_under(k, r)))
            .collect();
        if let Some((prev, v)) = &self.last
            && *prev == slice
        {
            return (v.clone(), false);
        }
        let v = Arc::new((self.f)(generation));
        self.last = Some((slice, v.clone()));
        (v, true)
    }
}

#[derive(Debug, Clone, Default)]
pub struct FrameGate {
    dirty: Option<u64>,
}

impl FrameGate {
    pub fn mark(&mut self, generation: u64) {
        self.dirty = Some(self.dirty.map_or(generation, |d| d.max(generation)));
    }

    pub fn take(&mut self) -> Option<u64> {
        self.dirty.take()
    }
}
