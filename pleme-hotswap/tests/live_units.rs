use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use pleme_hotswap::live::{
    Builder, Effect, EffectKey, Effector, FieldRule, Fields, Input, Keyed, Machine, Outcome,
    Reducer, RegisterError, ReloadClass, Schema, Stage, State,
};

fn f(pairs: &[(&str, &str)]) -> Fields {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn counter() -> Reducer<Fields> {
    Reducer::new("count", |i: &Input<'_, Fields>| {
        let n = i.prev_as::<u64>().copied().unwrap_or(0) + 1;
        let s: State = Arc::new(n);
        Ok((s, vec![]))
    })
}

#[test]
fn a_reducer_reads_its_own_previous_state() {
    let m = Builder::new(Schema::new())
        .reducer(counter())
        .build(f(&[("x", "0")]), "t")
        .unwrap();
    m.submit(f(&[("x", "1")]), "t");
    m.submit(f(&[("x", "2")]), "t");
    assert_eq!(m.current().state_as::<u64>("count"), Some(&3));
}

#[test]
fn a_dry_run_writes_nothing_to_the_log() {
    let m = Builder::new(Schema::new())
        .reducer(counter())
        .build(f(&[("x", "0")]), "t")
        .unwrap();
    let out = m.dry_run(f(&[("x", "1")]));
    assert!(out.plan().is_some());
    assert!(m.log().is_empty());
    m.submit(f(&[("x", "1")]), "t");
    assert_eq!(m.log().len(), 1);
    assert!(m.log()[0].outcome.plan().is_some());
}

#[test]
fn a_reentrant_refusal_names_the_next_generation() {
    let handle: Arc<OnceLock<Weak<Machine<Fields>>>> = Arc::new(OnceLock::new());
    let seen: Arc<std::sync::Mutex<Option<Outcome>>> = Arc::new(std::sync::Mutex::new(None));
    let (h, s) = (handle.clone(), seen.clone());
    let r = Reducer::new("re", move |i: &Input<'_, Fields>| {
        if let Some(m) = h.get().and_then(Weak::upgrade) {
            *s.lock().unwrap() = Some(m.submit(i.snapshot.clone(), "inner"));
        }
        let st: State = Arc::new(());
        Ok((st, vec![]))
    });
    let m = Arc::new(
        Builder::new(Schema::new())
            .reducer(r)
            .build(f(&[("x", "0")]), "t")
            .unwrap(),
    );
    handle.set(Arc::downgrade(&m)).ok();
    m.submit(f(&[("x", "1")]), "t");
    m.submit(f(&[("x", "2")]), "t");
    match seen.lock().unwrap().clone() {
        Some(Outcome::Refused {
            generation, stage, ..
        }) => {
            assert_eq!(stage, Stage::Reentrant);
            assert_eq!(generation, 2);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_panic_reason_carries_the_panic_text() {
    let r = Reducer::new("p", |i: &Input<'_, Fields>| {
        if i.generation > 0 {
            panic!("the probe broke");
        }
        let s: State = Arc::new(());
        Ok((s, vec![]))
    });
    let m = Builder::new(Schema::new())
        .reducer(r)
        .build(f(&[("x", "0")]), "t")
        .unwrap();
    match m.submit(f(&[("x", "1")]), "t") {
        Outcome::Refused { reason, .. } => assert_eq!(reason, "panicked: the probe broke"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_machine_reports_its_schema_switch_and_fingerprint() {
    let schema = Schema::new().rule(FieldRule::new("a", ReloadClass::Rebind));
    let on = Builder::new(schema.clone())
        .reducer(counter())
        .build(f(&[("a", "1")]), "t")
        .unwrap();
    let off = Builder::new(schema.clone())
        .enabled(false)
        .reducer(counter())
        .build(f(&[("a", "1")]), "t")
        .unwrap();
    assert!(on.enabled());
    assert!(!off.enabled());
    assert_eq!(on.schema(), &schema);
    assert_eq!(on.current().fingerprint(), "gen=0;count=1");
    assert_eq!(off.current().fingerprint(), "gen=0");
}

#[test]
fn a_move_equal_to_the_band_is_a_change() {
    let s = Schema::new().rule(FieldRule::new("g", ReloadClass::Hot).hysteresis(0.5));
    assert!(s.within_band("g", "1.0", "1.4"));
    assert!(!s.within_band("g", "1.0", "1.5"));
    assert!(!s.within_band("h", "1.0", "1.1"));
}

#[test]
fn a_fresh_lease_is_neither_stale_nor_expired() {
    let m = Builder::new(Schema::new())
        .build(f(&[("x", "0")]), "t")
        .unwrap();
    let lease = m.lease("w", Duration::from_secs(60));
    assert!(!m.stale(&lease));
    assert!(!lease.expired(lease.taken_at));
    m.submit(f(&[("x", "1")]), "t");
    let fresh = m.lease("w2", Duration::from_secs(60));
    assert!(!m.stale(&fresh));
    assert!(m.stale(&lease));
}

#[test]
fn registration_errors_say_what_is_wrong() {
    assert_eq!(
        RegisterError::Duplicate("a".into()).to_string(),
        "reducer a is registered twice"
    );
    assert_eq!(
        RegisterError::Cycle(vec!["a".into(), "b".into()]).to_string(),
        "reducers form a cycle among: a, b"
    );
    assert_eq!(
        RegisterError::Unknown {
            reducer: "a".into(),
            after: "z".into()
        }
        .to_string(),
        "reducer a runs after z, which is not registered"
    );
}

fn keyed(g: u64, sub: &str) -> Keyed {
    Keyed {
        key: EffectKey {
            generation: g,
            subscriber: sub.to_owned(),
            ordinal: 0,
        },
        effect: Effect::Rebind {
            component: "c".to_owned(),
        },
    }
}

#[test]
fn a_pending_effect_is_queued_once() {
    let mut fx = Effector::new(3);
    fx.enqueue(&[keyed(1, "a"), keyed(1, "a")]);
    fx.enqueue(&[keyed(1, "a")]);
    assert_eq!(fx.pending().len(), 1);
}

#[test]
fn one_failure_below_the_threshold_does_not_quarantine() {
    let mut fx = Effector::new(2);
    fx.enqueue(&[keyed(1, "a")]);
    let r = fx.drain(|_| Err("no".into()));
    assert!(r.quarantined.is_empty());
    assert!(fx.quarantined().is_empty());
    assert_eq!(fx.pending().len(), 1);
    let r = fx.drain(|_| Err("no".into()));
    assert_eq!(r.quarantined, vec![("a".to_owned(), 1)]);
}

#[test]
fn a_refusal_is_logged_but_a_refused_dry_run_is_not() {
    let r = Reducer::new("v", |i: &Input<'_, Fields>| {
        if i.snapshot.get("x").map(String::as_str) == Some("bad") {
            return Err("bad".into());
        }
        let s: State = Arc::new(());
        Ok((s, vec![]))
    });
    let m = Builder::new(Schema::new())
        .reducer(r)
        .build(f(&[("x", "0")]), "t")
        .unwrap();
    assert_eq!(m.dry_run(f(&[("x", "bad")])).kind(), "refused");
    assert!(m.log().is_empty());
    assert_eq!(m.submit(f(&[("x", "bad")]), "t").kind(), "refused");
    assert_eq!(m.log().len(), 1);
}
