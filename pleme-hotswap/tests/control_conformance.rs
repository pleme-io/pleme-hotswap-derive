use std::collections::BTreeMap;

use pleme_hotswap::control::{
    Action, CatalogEntry, Check, ControlSpec, Controller, Gate, Grant, Op, Receipt, SEALED,
    SurfaceSpec, TIERS, Verb, Verifier, set_field,
};
use pleme_hotswap::live::{Builder, FieldRule, Fields, Outcome, ReloadClass, Schema};
use serde_json::Value;
use sha2::Digest;

const VECTORS_SHA256: &str = "545e72a91d0f8615705305a8cf2ce5b36491dca86998e722fa868cc467bba793";

const GATES: [Gate; 15] = [
    Gate::Identity,
    Gate::Replay,
    Gate::Kill,
    Gate::Control,
    Gate::Capability,
    Gate::Tier,
    Gate::Ceiling,
    Gate::Shadow,
    Gate::Catalog,
    Gate::Harness,
    Gate::Sandbox,
    Gate::Kensa,
    Gate::Prepare,
    Gate::LiveCheck,
    Gate::Signal,
];

fn sha_hex(s: &str) -> String {
    sha2::Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

struct Keys(BTreeMap<String, String>);

impl Verifier for Keys {
    fn verify(&self, actor: &str, message: &str, signature: &str) -> bool {
        self.0
            .get(actor)
            .is_some_and(|k| sha_hex(&format!("{k}\n{message}")) == signature)
    }
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_owned)
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn fields(v: &Value) -> Fields {
    v.as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                .collect()
        })
        .unwrap_or_default()
}

fn schema(c: &Value) -> Schema {
    let mut sc = Schema::new();
    for r in c["schema"].as_array().unwrap() {
        let mut rule = FieldRule::new(
            r["prefix"].as_str().unwrap(),
            ReloadClass::parse(r["class"].as_str().unwrap()).unwrap(),
        );
        if r.get("secret").and_then(Value::as_bool) == Some(true) {
            rule = rule.secret();
        }
        sc = sc.rule(rule);
    }
    sc
}

fn surface(v: &Value) -> SurfaceSpec {
    let controls = v["controls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| ControlSpec {
            name: s(c, "name").unwrap(),
            path: s(c, "path").or_else(|| s(c, "name")).unwrap(),
            tier: s(c, "tier").unwrap(),
            kind: s(c, "kind").unwrap(),
            agent: c.get("agent").and_then(Value::as_bool).unwrap_or(false),
            ceiling: s(c, "ceiling"),
            revert_signal: s(c, "revert_signal"),
            shadow: c.get("shadow").and_then(Value::as_bool).unwrap_or(false),
            shadow_samples: c
                .get("shadow_samples")
                .and_then(Value::as_u64)
                .map_or(3, |n| u32::try_from(n).unwrap()),
            harness: s(c, "harness"),
            catalog: s(c, "catalog"),
            sandbox: s(c, "sandbox"),
        })
        .collect();
    let capabilities = v["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| Grant {
            principal: s(g, "principal").unwrap(),
            signed_by: s(g, "signed_by").unwrap_or_default(),
            controls: strs(&g["controls"]),
        })
        .collect();
    let checks = v["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| {
            let on = strs(&k["on"]);
            Check::field(
                &s(k, "name").unwrap(),
                on.iter().any(|o| o == "candidate"),
                on.iter().any(|o| o == "live"),
                &s(k, "path").unwrap(),
                Op::parse(&s(k, "op").unwrap()).unwrap(),
                &s(k, "value").unwrap(),
            )
        })
        .collect();
    SurfaceSpec {
        controls,
        capabilities,
        checks,
        kill_switch: s(v, "kill_switch").filter(|k| !k.is_empty()),
    }
}

fn catalog(v: &Value) -> Vec<CatalogEntry> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|e| CatalogEntry {
            id: s(e, "id").unwrap(),
            reviewed: e["reviewed"].as_bool().unwrap(),
            harness: e["harness"].as_bool().unwrap(),
            sandbox: strs(&e["sandbox"]),
        })
        .collect()
}

fn action(a: &Value, keys: &BTreeMap<String, String>) -> Action {
    let mut act = Action::new(
        &s(a, "actor").unwrap(),
        Verb::parse(&s(a, "verb").unwrap()).unwrap(),
        &s(a, "control").unwrap(),
        &s(a, "value").unwrap(),
        a["nonce"].as_u64().unwrap(),
    );
    let key = match s(a, "sign").unwrap().as_str() {
        "good" => keys.get(&act.actor).cloned(),
        "bad" => Some("k-wrong".to_owned()),
        _ => None,
    };
    if let Some(k) = key {
        let sig = sha_hex(&format!("{k}\n{}", act.message()));
        act = act.signed(&sig);
    }
    act
}

fn check_receipt(tag: &str, r: &Receipt, e: &Value, generation: u64) {
    if let Some(k) = s(e, "kind") {
        assert_eq!(r.kind.as_str(), k, "{tag}: kind ({})", r.reason);
    }
    assert_eq!(
        r.gate.map(|g| g.as_str().to_owned()),
        s(e, "gate"),
        "{tag}: gate ({})",
        r.reason
    );
    if let Some(g) = e.get("generation").and_then(Value::as_u64) {
        assert_eq!(generation, g, "{tag}: generation");
    }
    if let Some(p) = e.get("page").and_then(Value::as_bool) {
        assert_eq!(r.page, p, "{tag}: page");
    }
}

fn run_case(c: &Value, keys: &BTreeMap<String, String>) {
    let name = c["name"].as_str().unwrap();
    let builder = Builder::new(schema(c));
    let (ctl, refusals) = Controller::build(
        builder,
        fields(&c["initial"]),
        "initial",
        surface(&c["surface"]),
        catalog(&c["catalog"]),
        Keys(keys.clone()),
        |f: &Fields, p: &str, v: &str| Ok(set_field(f, p, v)),
    )
    .unwrap_or_else(|e| panic!("{name}: build: {e}"));
    let mut got: Vec<(String, String)> = refusals.into_iter().map(|r| (r.entry, r.why)).collect();
    got.sort();
    let mut want: Vec<(String, String)> = c["register"]["refusals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (s(r, "entry").unwrap(), s(r, "why").unwrap()))
        .collect();
    want.sort();
    assert_eq!(got, want, "{name}: registration refusals");
    let aw = match ctl.agent_writes() {
        Ok(()) => "ok".to_owned(),
        Err(w) => w,
    };
    assert_eq!(
        aw,
        s(&c["register"], "agent_writes").unwrap(),
        "{name}: agent writes"
    );
    for (i, step) in c["steps"].as_array().unwrap().iter().enumerate() {
        let tag = format!("{name} step {i}");
        let e = &step["expect"];
        if let Some(a) = step.get("act") {
            let r = ctl.act(&action(a, keys));
            check_receipt(&tag, &r, e, ctl.machine().generation());
            if let Some(cause) = s(e, "cause") {
                assert_eq!(ctl.machine().current().cause, cause, "{tag}: cause");
            }
        } else if let Some(f) = step.get("file") {
            let mut next = ctl.machine().current().snapshot.as_ref().clone();
            next.extend(fields(f));
            let out = ctl.machine().submit(next, "file");
            let kind = match out {
                Outcome::Committed(_) => "committed",
                Outcome::Refused { .. } => "refused",
                Outcome::Unchanged { .. } => "unchanged",
                Outcome::DryRun(_) => "dry_run",
            };
            assert_eq!(kind, s(e, "outcome").unwrap(), "{tag}: file outcome");
            assert_eq!(
                ctl.machine().generation(),
                e["generation"].as_u64().unwrap(),
                "{tag}: file generation"
            );
        } else if let Some(o) = step.get("observe") {
            let out = ctl.observe(&s(o, "control").unwrap(), o["ok"].as_bool().unwrap());
            if e.get("error").and_then(Value::as_bool) == Some(true) {
                assert!(out.is_err(), "{tag}: observe should fail");
            } else {
                assert_eq!(
                    u64::from(out.unwrap()),
                    e["samples"].as_u64().unwrap(),
                    "{tag}: samples"
                );
            }
        } else {
            let r = if step.get("tick").is_some() {
                ctl.tick()
            } else {
                ctl.signal(step["signal"].as_str().unwrap())
            };
            match (r, e.is_null()) {
                (None, true) => {}
                (Some(r), false) => check_receipt(&tag, &r, e, ctl.machine().generation()),
                (r, _) => panic!("{tag}: expected {e}, got {r:?}"),
            }
        }
        if let Some(want) = e.get("fields").or_else(|| step.get("fields")) {
            let live = ctl.machine().current().snapshot.as_ref().clone();
            for (k, v) in fields(want) {
                assert_eq!(live.get(&k), Some(&v), "{tag}: field {k}");
            }
        }
    }
    if let Some(want) = c.get("receipts").and_then(Value::as_array) {
        let got = ctl.receipts();
        assert_eq!(got.len(), want.len(), "{name}: receipt count");
        for (r, w) in got.iter().zip(want) {
            assert_eq!(r.seq, w["seq"].as_u64().unwrap(), "{name}: seq");
            assert_eq!(
                r.kind.as_str(),
                w["kind"].as_str().unwrap(),
                "{name}: receipt kind"
            );
            assert_eq!(
                r.gate.map(|g| g.as_str().to_owned()),
                s(w, "gate"),
                "{name}: receipt gate"
            );
            assert_eq!(r.actor, s(w, "actor").unwrap(), "{name}: receipt actor");
            assert_eq!(
                r.control,
                s(w, "control").unwrap(),
                "{name}: receipt control"
            );
            assert_eq!(r.value, s(w, "value").unwrap(), "{name}: receipt value");
        }
    }
    if let Some(want) = c.get("declaration") {
        let d = ctl.declaration();
        let got: Value = serde_json::from_str(&d.to_json()).unwrap();
        assert_eq!(&got, want, "{name}: declaration");
        let gaps: Vec<Value> = d.gaps().into_iter().map(Value::String).collect();
        assert_eq!(Value::Array(gaps), c["gaps"], "{name}: gaps");
    }
}

#[test]
fn every_control_vector_holds() {
    let raw = include_str!("../conformance/control/vectors.json");
    assert_eq!(
        sha_hex(raw),
        VECTORS_SHA256,
        "control vectors.json changed: recopy it into shikumi-go and bidama-settei and update every pin"
    );
    let doc: Value = serde_json::from_str(raw).unwrap();
    assert_eq!(strs(&doc["sealed"]), SEALED.map(str::to_owned).to_vec());
    assert_eq!(strs(&doc["tiers"]), TIERS.map(str::to_owned).to_vec());
    assert_eq!(
        strs(&doc["gates"]),
        GATES
            .iter()
            .map(|g| g.as_str().to_owned())
            .collect::<Vec<_>>()
    );
    let keys: BTreeMap<String, String> = doc["keys"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
        .collect();
    let cases = doc["cases"].as_array().unwrap();
    assert!(cases.len() >= 29);
    for c in cases {
        run_case(c, &keys);
    }
}
