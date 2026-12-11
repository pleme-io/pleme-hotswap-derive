use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use pleme_hotswap::live::{
    Builder, Effect, FieldRule, Fields, Input, Machine, Options, Outcome, Reducer, RegisterError,
    ReloadClass, Schema, State,
};
use serde_json::Value;
use sha2::Digest;

const VECTORS_SHA256: &str = "652a2217c809841f4937946e5c6a04067d3207669cc814dc5efcb90299ffb3f6";

#[derive(Debug)]
struct Probe {
    g: u64,
    slice: String,
    deps: String,
    re: String,
}

impl Probe {
    fn render(&self) -> String {
        format!(
            "g={};slice={};deps={};re={}",
            self.g, self.slice, self.deps, self.re
        )
    }
}

type Handle = Arc<OnceLock<Weak<Machine<Fields>>>>;

fn obj(v: &Value, k: &str) -> BTreeMap<String, String> {
    v.get(k)
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
                .collect()
        })
        .unwrap_or_default()
}

fn strs(v: &Value, k: &str) -> Vec<String> {
    v.get(k)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn hits(when: &BTreeMap<String, String>, snap: &Fields) -> bool {
    when.iter().any(|(k, v)| snap.get(k) == Some(v))
}

fn probe(spec: &Value, handle: Handle, budget: Duration) -> Reducer<Fields> {
    let name = spec["name"].as_str().unwrap().to_owned();
    let after = strs(spec, "after");
    let reads = strs(spec, "reads");
    let fail_on = obj(spec, "fail_on");
    let panic_on = obj(spec, "panic_on");
    let slow_on = obj(spec, "slow_on");
    let reenter_on = obj(spec, "reenter_on");
    let emit: Vec<(String, String)> = spec
        .get("emit")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|e| {
                    (
                        e["kind"].as_str().unwrap().to_owned(),
                        e["from"].as_str().unwrap().to_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let reads_c = reads.clone();
    let after_c = after.clone();
    let step = move |i: &Input<'_, Fields>| -> Result<(State, Vec<Effect>), String> {
        if hits(&fail_on, i.snapshot) {
            return Err("fail: probe refused".to_owned());
        }
        if hits(&panic_on, i.snapshot) {
            panic!("probe panic");
        }
        if hits(&slow_on, i.snapshot) {
            std::thread::sleep(budget * 4);
        }
        let mut re = "-".to_owned();
        if hits(&reenter_on, i.snapshot)
            && let Some(m) = handle.get().and_then(Weak::upgrade)
            && let Outcome::Refused { stage, .. } = m.submit(i.snapshot.clone(), "reenter")
        {
            re = format!("refused:{}", stage.as_str());
        }
        let slice: Vec<String> = i
            .snapshot
            .iter()
            .filter(|(k, _)| {
                reads_c.is_empty()
                    || reads_c
                        .iter()
                        .any(|r| pleme_hotswap::live::path_under(k, r))
            })
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        let mut deps: Vec<String> = after_c
            .iter()
            .filter_map(|d| i.dep_as::<Probe>(d).map(|p| format!("{d}@{}", p.g)))
            .collect();
        deps.sort();
        let deps = if deps.is_empty() {
            "-".to_owned()
        } else {
            deps.join(",")
        };
        let fx = emit
            .iter()
            .map(|(kind, from)| Effect::Intent {
                kind: kind.clone(),
                payload: i.snapshot.get(from).cloned().unwrap_or_default(),
            })
            .collect();
        let state: State = Arc::new(Probe {
            g: i.generation,
            slice: slice.join(","),
            deps,
            re,
        });
        Ok((state, fx))
    };
    let after_refs: Vec<&str> = after.iter().map(String::as_str).collect();
    let read_refs: Vec<&str> = reads.iter().map(String::as_str).collect();
    Reducer::new(&name, step)
        .after(&after_refs)
        .reads(&read_refs)
}

fn schema_of(case: &Value) -> Schema {
    let mut s = Schema::new();
    for r in case["schema"].as_array().unwrap() {
        let class = ReloadClass::parse(r["class"].as_str().unwrap()).unwrap();
        let mut rule = FieldRule::new(r["prefix"].as_str().unwrap(), class);
        if let Some(c) = r.get("component").and_then(Value::as_str) {
            rule = rule.component(c);
        }
        if r.get("secret").and_then(Value::as_bool) == Some(true) {
            rule = rule.secret();
        }
        if let Some(h) = r.get("hysteresis").and_then(Value::as_f64) {
            rule = rule.hysteresis(h);
        }
        s = s.rule(rule);
    }
    s
}

fn fields(v: &Value) -> Fields {
    v.as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
        .collect()
}

fn states_of(m: &Machine<Fields>) -> BTreeMap<String, String> {
    m.current()
        .states
        .iter()
        .map(|(k, v)| {
            let p = (**v).as_any().downcast_ref::<Probe>().unwrap();
            (k.clone(), p.render())
        })
        .collect()
}

fn run_case(case: &Value) {
    let name = case["name"].as_str().unwrap();
    let opts = &case["options"];
    let budget = Duration::from_millis(
        opts.get("prepare_budget_ms")
            .and_then(Value::as_u64)
            .unwrap_or(2000),
    );
    let options = Options {
        enabled: opts.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        prepare_budget: Some(budget),
        max_applies: opts.get("max_applies").and_then(Value::as_array).map(|a| {
            (
                usize::try_from(a[0].as_u64().unwrap()).unwrap(),
                Duration::from_millis(a[1].as_u64().unwrap()),
            )
        }),
    };
    let handle: Handle = Arc::new(OnceLock::new());
    let mut b = Builder::new(schema_of(case)).options(options);
    for r in case["reducers"].as_array().unwrap() {
        b = b.reducer(probe(r, handle.clone(), budget));
    }
    let refuse = obj(opts, "validate_refuse");
    if !refuse.is_empty() {
        b = b.validate(move |s: &Fields| {
            if hits(&refuse, s) {
                Err("invalid".to_owned())
            } else {
                Ok(())
            }
        });
    }
    let built = b.build(fields(&case["initial"]), "initial");
    if let Some(want) = case.get("register_error") {
        let err = built
            .err()
            .unwrap_or_else(|| panic!("{name}: registration must fail"));
        let names = strs(want, "names");
        let got = match err {
            RegisterError::Cycle(n) => ("cycle", n),
            RegisterError::Unknown { reducer, after } => ("unknown", vec![reducer, after]),
            RegisterError::Duplicate(n) => ("duplicate", vec![n]),
            other => panic!("{name}: unexpected {other}"),
        };
        assert_eq!(got, (want["kind"].as_str().unwrap(), names), "{name}");
        return;
    }
    let m = Arc::new(built.unwrap_or_else(|e| panic!("{name}: {e}")));
    handle.set(Arc::downgrade(&m)).ok();
    if let Some(order) = case.get("order") {
        let want: Vec<String> = order
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(m.order(), want, "{name}: order");
    }
    let base = Instant::now();
    for (n, step) in case["steps"].as_array().unwrap().iter().enumerate() {
        let cand = fields(&step["submit"]);
        let out = if step.get("dry_run").and_then(Value::as_bool) == Some(true) {
            m.dry_run(cand)
        } else {
            let at = base
                + Duration::from_millis(step.get("at_ms").and_then(Value::as_u64).unwrap_or(0));
            m.submit_at(cand, "vector", at)
        };
        let e = &step["expect"];
        let tag = format!("{name} step {n}");
        assert_eq!(out.kind(), e["outcome"].as_str().unwrap(), "{tag}: {out:?}");
        if matches!(e["outcome"].as_str(), Some("committed" | "dry_run")) {
            assert!(out.plan().is_some(), "{tag}: plan");
        }
        if let Some(g) = e.get("generation").and_then(Value::as_u64) {
            let got = match &out {
                Outcome::Committed(p) | Outcome::DryRun(p) => p.generation,
                Outcome::Unchanged { generation } | Outcome::Refused { generation, .. } => {
                    *generation
                }
            };
            assert_eq!(got, g, "{tag}: generation");
        }
        if let Outcome::Refused {
            stage,
            subscriber,
            reason,
            ..
        } = &out
        {
            if let Some(s) = e.get("stage").and_then(Value::as_str) {
                assert_eq!(stage.as_str(), s, "{tag}: stage");
            }
            if let Some(s) = e.get("subscriber").and_then(Value::as_str) {
                assert_eq!(subscriber.as_deref(), Some(s), "{tag}: subscriber");
            }
            if let Some(p) = e.get("reason_prefix").and_then(Value::as_str) {
                assert!(reason.starts_with(p), "{tag}: reason {reason}");
            }
        }
        if let Some(p) = out.plan() {
            if e.get("ran").is_some() {
                assert_eq!(p.ran, strs(e, "ran"), "{tag}: ran");
            }
            if e.get("changed").is_some() {
                assert_eq!(p.changed, strs(e, "changed"), "{tag}: changed");
            }
            if let Some(c) = e.get("class").and_then(Value::as_str) {
                assert_eq!(p.class.as_str(), c, "{tag}: class");
            }
            if e.get("effects").is_some() {
                let got: Vec<String> = p.effects.iter().map(ToString::to_string).collect();
                assert_eq!(got, strs(e, "effects"), "{tag}: effects");
            }
        }
        if let Some(g) = e.get("live_generation").and_then(Value::as_u64) {
            assert_eq!(m.generation(), g, "{tag}: live generation");
        }
        if let Some(want) = e.get("states").and_then(Value::as_object) {
            let got = states_of(&m);
            if want.is_empty() {
                assert!(got.is_empty(), "{tag}: states {got:?}");
            }
            for (k, v) in want {
                assert_eq!(
                    got.get(k).map(String::as_str),
                    v.as_str(),
                    "{tag}: state {k}"
                );
            }
        }
        if let Some(want) = e.get("log_diff").and_then(Value::as_array) {
            let rec = m.log().last().cloned().unwrap();
            let got: Vec<Vec<String>> = rec
                .diff
                .iter()
                .map(|c| {
                    vec![
                        c.path.clone(),
                        c.from.clone().unwrap_or_default(),
                        c.to.clone().unwrap_or_default(),
                    ]
                })
                .collect();
            let want: Vec<Vec<String>> = want
                .iter()
                .map(|r| {
                    r.as_array()
                        .unwrap()
                        .iter()
                        .map(|x| x.as_str().unwrap().to_owned())
                        .collect()
                })
                .collect();
            assert_eq!(got, want, "{tag}: log diff");
        }
    }
}

#[test]
fn every_conformance_vector_holds() {
    let raw = include_str!("../conformance/live/vectors.json");
    let digest = sha2::Sha256::digest(raw.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        hex, VECTORS_SHA256,
        "vectors.json changed: recopy it into bidama-settei and update both pins"
    );
    let doc: Value = serde_json::from_str(raw).unwrap();
    let cases = doc["cases"].as_array().unwrap();
    assert!(cases.len() >= 18);
    for c in cases {
        run_case(c);
    }
}
