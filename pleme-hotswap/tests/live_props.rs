use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use pleme_hotswap::live::{
    Builder, Coalescer, Effect, EffectKey, Effector, Fields, FrameGate, Generation, Input, Keyed,
    Machine, Outcome, Reducer, Schema, Selector, State,
};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

#[derive(Debug)]
struct Sum(u64, String);

fn graph(rng: &mut Rng, n: usize) -> Vec<(String, Vec<String>, Vec<String>)> {
    (0..n)
        .map(|i| {
            let name = format!("r{i:02}");
            let after: Vec<String> = (0..i)
                .filter(|_| rng.below(3) == 0)
                .map(|j| format!("r{j:02}"))
                .collect();
            let reads = vec![format!("k{}", rng.below(4))];
            (name, after, reads)
        })
        .collect()
}

fn machine(
    spec: &[(String, Vec<String>, Vec<String>)],
    fail_value: &str,
    initial: Fields,
) -> Machine<Fields> {
    let mut b = Builder::new(Schema::new());
    let mut order: Vec<usize> = (0..spec.len()).collect();
    order.reverse();
    for i in order {
        let (name, after, reads) = spec[i].clone();
        let fail = fail_value.to_owned();
        let me = name.clone();
        let after_c = after.clone();
        let step = move |inp: &Input<'_, Fields>| -> Result<(State, Vec<Effect>), String> {
            let own: u64 = inp.snapshot.values().map(|v| v.len() as u64).sum();
            if inp.generation > 0 && inp.snapshot.values().any(|v| *v == fail) && me.ends_with('3')
            {
                return Err("refuse".to_owned());
            }
            let dep: u64 = after_c
                .iter()
                .filter_map(|d| inp.dep_as::<Sum>(d))
                .map(|s| s.0)
                .sum();
            let s: State = Arc::new(Sum(own + dep + inp.generation, me.clone()));
            Ok((
                s,
                vec![Effect::Intent {
                    kind: me.clone(),
                    payload: inp.generation.to_string(),
                }],
            ))
        };
        let a: Vec<&str> = after.iter().map(String::as_str).collect();
        let r: Vec<&str> = reads.iter().map(String::as_str).collect();
        b = b.reducer(Reducer::new(&name, step).after(&a).reads(&r));
    }
    b.build(initial, "initial").unwrap()
}

fn cfg(rng: &mut Rng) -> Fields {
    (0..4)
        .map(|k| {
            (
                format!("k{k}"),
                ["a", "bb", "ccc", "BAD"][usize::try_from(rng.below(4)).unwrap()].to_owned(),
            )
        })
        .collect()
}

#[test]
fn random_graphs_run_in_an_order_that_respects_every_edge() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..200 {
        let n = usize::try_from(rng.below(12) + 1).unwrap();
        let spec = graph(&mut rng, n);
        let m = machine(&spec, "NEVER", cfg(&mut rng));
        let order = m.order();
        let pos = |x: &str| order.iter().position(|o| o == x).unwrap();
        for (name, after, _) in &spec {
            for d in after {
                assert!(pos(d) < pos(name), "{d} must run before {name}: {order:?}");
            }
        }
    }
}

#[test]
fn replaying_the_same_changes_gives_the_same_states_and_effects() {
    let mut rng = Rng(42);
    for _ in 0..60 {
        let n = usize::try_from(rng.below(8) + 2).unwrap();
        let spec = graph(&mut rng, n);
        let init = cfg(&mut rng);
        let changes: Vec<Fields> = (0..15).map(|_| cfg(&mut rng)).collect();
        let a = machine(&spec, "BAD", init.clone());
        let b = machine(&spec, "BAD", init);
        let mut fa = Vec::new();
        let mut fb = Vec::new();
        for c in &changes {
            fa.push(format!("{:?}", a.submit(c.clone(), "x")));
            fb.push(format!("{:?}", b.submit(c.clone(), "x")));
        }
        assert_eq!(fa, fb);
        assert_eq!(a.current().fingerprint(), b.current().fingerprint());
    }
}

#[test]
fn a_refused_generation_leaves_every_state_untouched() {
    let mut rng = Rng(7);
    for _ in 0..100 {
        let n = usize::try_from(rng.below(8) + 4).unwrap();
        let spec = graph(&mut rng, n);
        let m = machine(&spec, "BAD", cfg(&mut rng));
        let c = cfg(&mut rng);
        let before = m.current().fingerprint();
        let gen_before = m.generation();
        if let Outcome::Refused { .. } = m.submit(c, "x") {
            assert_eq!(m.current().fingerprint(), before);
            assert_eq!(m.generation(), gen_before);
        }
    }
}

#[test]
fn concurrent_readers_always_see_a_whole_generation() {
    let spec = vec![
        ("a".to_owned(), vec![], vec![]),
        ("b".to_owned(), vec!["a".to_owned()], vec![]),
    ];
    let init: Fields = [("k0".to_owned(), "0".to_owned())].into_iter().collect();
    let m = Arc::new(machine(&spec, "NEVER", init));
    let stop = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let m = m.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut seen = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let g = m.current();
                    let v: u64 = g.snapshot["k0"].parse().unwrap();
                    let a = g.state_as::<Sum>("a").unwrap().0;
                    let b = g.state_as::<Sum>("b").unwrap().0;
                    let own = g.snapshot["k0"].len() as u64;
                    assert_eq!(a, own + g.n);
                    assert_eq!(b, own + a + g.n);
                    seen = seen.max(v);
                }
                seen
            })
        })
        .collect();
    for i in 1..=300u64 {
        let c: Fields = [("k0".to_owned(), i.to_string())].into_iter().collect();
        assert_eq!(m.submit(c, "w").kind(), "committed");
    }
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
    assert_eq!(m.generation(), 300);
}

fn keyed(g: u64, sub: &str, o: u32) -> Keyed {
    Keyed {
        key: EffectKey {
            generation: g,
            subscriber: sub.to_owned(),
            ordinal: o,
        },
        effect: Effect::Intent {
            kind: "k".to_owned(),
            payload: String::new(),
        },
    }
}

#[test]
fn effects_are_idempotent_by_key() {
    let mut fx = Effector::new(3);
    let mut runs = 0;
    fx.enqueue(&[keyed(1, "a", 0)]);
    let r = fx.drain(|_| {
        runs += 1;
        Ok(())
    });
    assert_eq!(r.applied.len(), 1);
    fx.enqueue(&[keyed(1, "a", 0)]);
    fx.drain(|_| {
        runs += 1;
        Ok(())
    });
    assert_eq!(runs, 1);
    assert!(fx.pending().is_empty());
}

#[test]
fn a_failing_reducer_is_quarantined_and_the_rest_proceed() {
    let mut fx = Effector::new(2);
    for g in 1..=3 {
        fx.enqueue(&[keyed(g, "bad", 0), keyed(g, "good", 0)]);
        fx.drain(|k| {
            if k.key.subscriber == "bad" {
                panic!("effect panic")
            }
            Ok(())
        });
    }
    assert_eq!(fx.quarantined().get("bad"), Some(&1));
    assert!(fx.quarantined().get("good").is_none());
    assert!(fx.pending().iter().all(|k| k.key.subscriber == "bad"));
    fx.release("bad");
    let r = fx.drain(|_| Ok(()));
    assert_eq!(r.applied.len(), 3);
}

#[test]
fn a_lease_holds_its_generation_until_dropped() {
    let spec = vec![("a".to_owned(), vec![], vec![])];
    let init: Fields = [("k0".to_owned(), "0".to_owned())].into_iter().collect();
    let m = machine(&spec, "NEVER", init);
    let lease = m.lease("worker", Duration::from_millis(50));
    let c: Fields = [("k0".to_owned(), "1".to_owned())].into_iter().collect();
    m.submit(c, "w");
    assert!(m.stale(&lease));
    assert_eq!(lease.generation.n, 0);
    assert_eq!(m.oldest_live(), Some((0, vec!["worker".to_owned()])));
    assert!(lease.expired(Instant::now() + Duration::from_millis(60)));
    drop(lease);
    assert_eq!(m.oldest_live(), None);
}

#[test]
fn a_selector_recomputes_only_when_its_slice_moves() {
    let spec = vec![("a".to_owned(), vec![], vec![])];
    let init: Fields = [
        ("k0".to_owned(), "0".to_owned()),
        ("k1".to_owned(), "0".to_owned()),
    ]
    .into_iter()
    .collect();
    let m = machine(&spec, "NEVER", init);
    let mut sel = Selector::new(&["k1"], |g: &Generation<Fields>| g.snapshot["k1"].clone());
    let (_, first) = sel.select(&m.current());
    assert!(first);
    m.submit(
        [
            ("k0".to_owned(), "9".to_owned()),
            ("k1".to_owned(), "0".to_owned()),
        ]
        .into_iter()
        .collect(),
        "w",
    );
    assert!(!sel.select(&m.current()).1);
    m.submit(
        [
            ("k0".to_owned(), "9".to_owned()),
            ("k1".to_owned(), "5".to_owned()),
        ]
        .into_iter()
        .collect(),
        "w",
    );
    let (v, moved) = sel.select(&m.current());
    assert!(moved);
    assert_eq!(*v, "5");
}

#[test]
fn a_burst_of_generations_draws_one_frame() {
    let mut gate = FrameGate::default();
    for g in [3, 4, 5] {
        gate.mark(g);
    }
    assert_eq!(gate.take(), Some(5));
    assert_eq!(gate.take(), None);
}

#[test]
fn a_burst_coalesces_to_the_latest_after_quiet() {
    let t0 = Instant::now();
    let mut c = Coalescer::new(Duration::from_millis(250));
    c.offer(1, t0);
    c.offer(2, t0 + Duration::from_millis(100));
    assert_eq!(c.ready(t0 + Duration::from_millis(200)), None);
    assert_eq!(c.ready(t0 + Duration::from_millis(400)), Some(2));
    assert_eq!(c.ready(t0 + Duration::from_millis(900)), None);
}
