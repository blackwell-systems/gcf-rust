//! Property/fuzz coverage for GCF v3.6.0 constant-column factoring (SPEC 7.4.7)
//! and value-grouping (SPEC 7.4.8). Mirrors the Go reference harness
//! (constant_grouping_fuzz_test.go):
//!  - constant-biased arrays round-trip through the default encoder (which factors);
//!  - opt-in grouped keyed sets round-trip as a set keyed by the key field;
//!  - mutated factored/grouped wire must Err, never panic;
//!  - the v3.6.0 markers do not reclassify payloads of another shape.
//!
//! The hazard pool plants marker-like field NAMES and VALUES, including the `^{`
//! family, so a value that LOOKS like a clause/subheader/marker still decodes as
//! plain data.

use gcf::{decode_generic, encode_generic, encode_generic_grouped};
use serde_json::{Map, Value};

// Iteration count: default is a fast, deterministic sweep; GCF_FUZZ_ITERS raises it
// for a long run. Each harness is seeded distinctly so a failure is reproducible.
fn iterations(default: usize) -> usize {
    std::env::var("GCF_FUZZ_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

// Deterministic xorshift64 (matches the repo's other fuzz harnesses).
struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

// hazardStrings mimic v3.6.0 syntax tokens (clauses, subheaders, structural markers)
// so the generators can plant them as field names and values. Discrimination is the
// point: a name or value that LOOKS like a grouping clause, a constant entry, a
// subheader, or another shape's marker must still decode as plain data, never
// reclassify the payload.
const HAZARD_STRINGS: &[&str] = &[
    "group=dept",
    "group=",
    "region=us-east",
    "= [1]",
    "k=v [1]",
    "dept=Sales [2]",
    "}",
    "{a}",
    "[2]",
    "[2:]",
    "[0]",
    "[?]",
    "## section",
    ".field",
    "@id",
    "@0",
    "a|b",
    "-",
    "~",
    "^",
    "^{abc",
    "^{a}",
    "^{",
    "^x",
    "^{a,b}",
];

// Adversarial scalar pool: markers, delimiters, numeric-like, quoting-triggers, plus
// bools/ints/floats/null. Together with the hazard strings this exercises every
// quoting branch of the constant-value formatter.
fn gen_adversarial_scalar(rng: &mut Rng) -> Value {
    match rng.below(14) {
        0 => Value::Null,
        1 => Value::Bool(true),
        2 => Value::Bool(false),
        3 => Value::Number(serde_json::Number::from(rng.next_u64() as i64)),
        4 => Value::Number(serde_json::Number::from(-(rng.below(1000) as i64))),
        5 => Value::Number(serde_json::Number::from_f64(1.5).unwrap()),
        6 => Value::String(String::new()),
        7 => Value::String("true".into()),
        8 => Value::String("-".into()),
        9 => Value::String("~".into()),
        10 => Value::String("a,b".into()),
        11 => Value::String("x}y".into()),
        12 => Value::String("  pad ".into()),
        _ => {
            let n = 1 + rng.below(4);
            let alphabet = ['a', 'B', '0', '=', '|', ',', '"', '>', '中'];
            Value::String(
                (0..n)
                    .map(|_| alphabet[rng.below(alphabet.len())])
                    .collect(),
            )
        }
    }
}

fn hazard_value(rng: &mut Rng) -> Value {
    if rng.below(3) == 0 {
        Value::String(HAZARD_STRINGS[rng.below(HAZARD_STRINGS.len())].to_string())
    } else {
        gen_adversarial_scalar(rng)
    }
}

fn gen_scalar(rng: &mut Rng) -> Value {
    match rng.below(5) {
        0 => Value::Number(serde_json::Number::from(rng.below(100) as i64)),
        1 => Value::Bool(rng.below(2) == 0),
        2 => Value::Null,
        _ => {
            let n = 1 + rng.below(5);
            let alphabet = ['a', 'b', 'c', 'X', 'y', 'z', '0', '1'];
            Value::String(
                (0..n)
                    .map(|_| alphabet[rng.below(alphabet.len())])
                    .collect(),
            )
        }
    }
}

// genBareKey: a safe bare identifier.
fn gen_bare_key(rng: &mut Rng) -> String {
    let first = ['a', 'b', 'c', 'd', 'e', 'f', 'g', 'x', 'y', 'z', '_'];
    let mut s = String::new();
    s.push(first[rng.below(first.len())]);
    let n = rng.below(4);
    let rest = ['a', 'b', 'c', '0', '1', '2', '_'];
    for _ in 0..n {
        s.push(rest[rng.below(rest.len())]);
    }
    s
}

// genKey: sometimes adversarial (incl "=", "", "|", quoting-required).
fn gen_key(rng: &mut Rng) -> String {
    match rng.below(5) {
        0 => "=".to_string(),
        1 => String::new(),
        2 => "a|b".to_string(),
        3 => "a=b".to_string(),
        _ => {
            let alphabet = ['a', 'B', ' ', '>', ',', '中', '='];
            let n = 1 + rng.below(4);
            (0..n)
                .map(|_| alphabet[rng.below(alphabet.len())])
                .collect()
        }
    }
}

// genFieldName returns mostly bare keys, sometimes a quoting-required key (including
// names that contain "=", which must NOT be read as a constant-column separator, and
// names that mimic other markers). Never returns a name already used.
fn gen_field_name(rng: &mut Rng, used: &mut std::collections::HashSet<String>) -> String {
    loop {
        let f = match rng.below(4) {
            0 => gen_key(rng),
            1 => HAZARD_STRINGS[rng.below(HAZARD_STRINGS.len())].to_string(),
            _ => gen_bare_key(rng),
        };
        if used.insert(f.clone()) {
            return f;
        }
    }
}

// --- constant-column factoring: constant-biased generator ---------------------------

// genConstBiasedArray builds a tabular array (>=2 records, scalar leaves only) in which
// a random subset of fields is held constant across every record, drawing constant
// values from the adversarial pool so the factored value hits the quoting path.
// Sometimes every field is constant, exercising the all-constant / last-column-retained
// edge of SPEC 7.4.7.1.
fn gen_const_biased_array(rng: &mut Rng) -> Value {
    let n = 2 + rng.below(6); // 2..7 records
    let k = 1 + rng.below(5); // 1..5 fields
    let mut used = std::collections::HashSet::new();
    let mut fields = Vec::new();
    while fields.len() < k {
        fields.push(gen_field_name(rng, &mut used));
    }
    let mut const_val: Map<String, Value> = Map::new();
    let force_all = rng.below(8) == 0; // ~12% all-constant
    for f in &fields {
        if force_all || rng.below(2) == 0 {
            const_val.insert(f.clone(), hazard_value(rng));
        }
    }
    let mut arr = Vec::with_capacity(n);
    for _ in 0..n {
        let mut rec = Map::new();
        for f in &fields {
            if let Some(v) = const_val.get(f) {
                rec.insert(f.clone(), v.clone());
            } else if rng.below(4) == 0 {
                rec.insert(f.clone(), hazard_value(rng));
            } else {
                rec.insert(f.clone(), gen_scalar(rng));
            }
        }
        arr.push(Value::Object(rec));
    }
    Value::Array(arr)
}

// header_has_factored_column reports whether the first tabular header contains a
// name=value entry.
fn header_has_factored_column(gcf: &str) -> bool {
    for line in gcf.lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            let full = format!("## {}", rest);
            if let (Some(open), Some(close)) = (full.find('{'), full.rfind('}')) {
                if close > open && full[open..close].contains('=') {
                    return true;
                }
            }
        }
    }
    false
}

#[test]
fn test_property_round_trip_constant_biased() {
    let its = iterations(100_000);
    let mut rng = Rng(0xC0);
    let mut factored = 0;
    for i in 0..its {
        let val = gen_const_biased_array(&mut rng);
        let gcf_text = encode_generic(&val).unwrap();
        if header_has_factored_column(&gcf_text) {
            factored += 1;
        }
        let decoded = decode_generic(&gcf_text).unwrap_or_else(|e| {
            panic!(
                "iteration {}: decode failed: {}\n  input: {}\n  gcf: {:?}",
                i, e, val, gcf_text
            )
        });
        assert_eq!(
            val, decoded,
            "iteration {}: round-trip mismatch\n  gcf: {:?}",
            i, gcf_text
        );
    }
    assert!(
        factored > 0,
        "coverage gap: no factored headers produced in {} iterations",
        its
    );
    eprintln!(
        "PASS: {} constant-biased arrays round-tripped ({} factored headers)",
        its, factored
    );
}

// --- value-grouping: keyed-set generator --------------------------------------------

// gen_grouped_set builds a keyed set suitable for encode_generic_grouped: a unique key
// field, a low-cardinality group field (values drawn adversarially, including null,
// brackets, commas, "="), and 0..3 extra scalar fields some of which may be constant.
// Key uniqueness is by construction, so the encoder never errors on this input.
fn gen_grouped_set(rng: &mut Rng) -> (Value, String, String) {
    let key_field = "k".to_string();
    let group_field = "g".to_string();
    let n = 2 + rng.below(8); // 2..9 records
                              // a small pool of distinct group values, drawn from the hazard pool so a group
                              // value may mimic a subheader, a clause, or another marker and must still round-trip.
    let pool_size = 1 + rng.below(4);
    let mut pool: Vec<Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    while pool.len() < pool_size {
        let v = hazard_value(rng);
        let kkey = format!("{:?}", v);
        if seen.insert(kkey) {
            pool.push(v);
        }
    }
    // extra fields, some constant; names may require quoting (incl "=").
    let extra_n = rng.below(4);
    let mut used: std::collections::HashSet<String> =
        ["k".to_string(), "g".to_string()].into_iter().collect();
    let mut extras = Vec::new();
    while extras.len() < extra_n {
        extras.push(gen_field_name(rng, &mut used));
    }
    let mut extra_const: Map<String, Value> = Map::new();
    for f in &extras {
        if rng.below(2) == 0 {
            extra_const.insert(f.clone(), hazard_value(rng));
        }
    }
    let mut arr = Vec::with_capacity(n);
    for i in 0..n {
        let mut rec = Map::new();
        rec.insert(key_field.clone(), Value::String(format!("k{:04}", i)));
        rec.insert(group_field.clone(), pool[rng.below(pool.len())].clone());
        for f in &extras {
            if let Some(v) = extra_const.get(f) {
                rec.insert(f.clone(), v.clone());
            } else if rng.below(4) == 0 {
                rec.insert(f.clone(), hazard_value(rng));
            } else {
                rec.insert(f.clone(), gen_scalar(rng));
            }
        }
        arr.push(Value::Object(rec));
    }
    (Value::Array(arr), key_field, group_field)
}

// Set equality by key field: sort both by key, then order-insensitive deep-equal.
fn set_equal_by_key(a: &[Value], b: &[Value], key: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let keyf = |v: &Value| -> String {
        v.as_object()
            .and_then(|m| m.get(key))
            .map(|k| format!("{}", k))
            .unwrap_or_default()
    };
    let mut aa: Vec<&Value> = a.iter().collect();
    let mut bb: Vec<&Value> = b.iter().collect();
    aa.sort_by_key(|v| keyf(v));
    bb.sort_by_key(|v| keyf(v));
    aa.iter().zip(bb.iter()).all(|(x, y)| x == y)
}

#[test]
fn test_property_round_trip_grouped() {
    let its = iterations(100_000);
    let mut rng = Rng(0x6C);
    for i in 0..its {
        let (val, kf, gf) = gen_grouped_set(&mut rng);
        let gcf_text = encode_generic_grouped(&val, &kf, &gf).unwrap_or_else(|e| {
            panic!(
                "iteration {}: encode_generic_grouped failed on valid keyed set: {}\n  input: {}",
                i, e, val
            )
        });
        let decoded = decode_generic(&gcf_text).unwrap_or_else(|e| {
            panic!(
                "iteration {}: decode failed: {}\n  input: {}\n  gcf: {:?}",
                i, e, val, gcf_text
            )
        });
        let decoded_arr = match &decoded {
            Value::Array(a) => a,
            other => panic!(
                "iteration {}: grouped decode did not yield an array: {:?}",
                i, other
            ),
        };
        let input_arr = val.as_array().unwrap();
        assert_eq!(
            decoded_arr.len(),
            input_arr.len(),
            "iteration {}: record count mismatch\n  gcf: {:?}",
            i,
            gcf_text
        );
        assert!(
            set_equal_by_key(input_arr, decoded_arr, &kf),
            "iteration {}: grouped round-trip mismatch\n  input: {}\n  gcf: {:?}\n  decoded: {}",
            i,
            val,
            gcf_text,
            decoded
        );
    }
    eprintln!("PASS: {} grouped keyed sets round-tripped", its);
}

// --- decoder robustness (mutation) --------------------------------------------------

fn mutate(rng: &mut Rng, mut b: Vec<u8>) -> Vec<u8> {
    if b.is_empty() {
        return vec![rng.below(128) as u8];
    }
    match rng.below(6) {
        0 => {
            // flip a bit
            let i = rng.below(b.len());
            b[i] ^= 1u8 << rng.below(8);
        }
        1 => {
            // delete a byte
            let i = rng.below(b.len());
            b.remove(i);
        }
        2 => {
            // insert a structural byte
            let i = rng.below(b.len() + 1);
            let ch = b"|{}[]=@#.-~\"\n "[rng.below(13)];
            b.insert(i, ch);
        }
        3 => {
            // truncate
            b.truncate(rng.below(b.len()));
        }
        4 => {
            // duplicate a fragment
            let i = rng.below(b.len());
            let frag = b[i..].to_vec();
            b.splice(i..i, frag);
        }
        _ => {
            // random byte
            let i = rng.below(b.len());
            b[i] = rng.below(128) as u8;
        }
    }
    b
}

// Mutate valid factored/grouped wire and require the decoder to error cleanly, never
// panic, on the result. A panic here is a parser bug.
#[test]
fn test_constant_grouped_decode_robustness() {
    let its = iterations(100_000);
    let mut rng = Rng(0xF0);
    for _ in 0..its {
        let wire = if rng.below(2) == 0 {
            encode_generic(&gen_const_biased_array(&mut rng)).unwrap()
        } else {
            let (arr, kf, gf) = gen_grouped_set(&mut rng);
            match encode_generic_grouped(&arr, &kf, &gf) {
                Ok(w) => w,
                Err(_) => continue,
            }
        };
        let mut b = wire.into_bytes();
        let m = 1 + rng.below(4);
        for _ in 0..m {
            b = mutate(&mut rng, b);
        }
        // Lossy UTF-8 is fine: the decoder takes &str, and a panic (not an Err) is the
        // only failure this harness guards against.
        let input = String::from_utf8_lossy(&b).into_owned();
        let _ = decode_generic(&input); // an error is fine; a panic is not
    }
    eprintln!("PASS: {} mutated inputs decoded without panic", its);
}

// Pin that the v3.6.0 markers do not reclassify a payload of another shape: an
// @-marked field without a group= clause stays invalid (not silently grouped), a keyed
// map stays a map (decodes to an object), and a flat tabular array stays flat.
#[test]
fn test_shape_discrimination() {
    // @-key field without group= must be rejected, not treated as a grouped section.
    match decode_generic("GCF profile=generic\n## [2]{@id,x}\nu1|1\nu2|2\n") {
        Ok(_) => panic!("@-marked field without group= should be rejected"),
        Err(e) => assert!(
            e.contains("invalid field name"),
            "unexpected error category for @-without-group: {}",
            e
        ),
    }
    // Keyed map [N:] decodes to an object, not an array; group= must not intercept it.
    let got = decode_generic("GCF profile=generic\n## [2:]{key,x}\na|1\nb|2\n")
        .expect("keyed map decode failed");
    assert!(
        got.is_object(),
        "keyed map [N:] decoded as {:?}, want an object",
        got
    );
    // A flat tabular array with no constant column stays flat and round-trips.
    let flat = serde_json::json!([
        {"id": "u1", "r": "a"},
        {"id": "u2", "r": "b"}
    ]);
    let wire = encode_generic(&flat).unwrap();
    assert!(
        !header_has_factored_column(&wire),
        "flat array with varying columns should not factor: {:?}",
        wire
    );
    let dec = decode_generic(&wire).expect("flat decode failed");
    assert_eq!(flat, dec, "flat round-trip failed: wire={:?}", wire);
}

// Seed-corpus panic-freedom entrypoint (parity with the Go FuzzConstantGroupedDecode
// seeds). The invariant is panic-freedom on arbitrary input.
#[test]
fn test_seed_corpus_no_panic() {
    let seeds = [
        "GCF profile=generic\n## [2]{id,region=us-east,level}\nu1|3\nu2|1\n",
        "GCF profile=generic\n## [2]{a=1,b}\n2\n2\n",
        "GCF profile=generic\n## [2]{@id,dept,x} group=dept\ndept=Sales [2]\nu1|1\nu2|2\n",
        "GCF profile=generic\n## [1]{@id,g,x} group=g\ng=- [1]\nu1|1\n",
    ];
    for s in seeds {
        let _ = decode_generic(s); // must not panic
    }
}
