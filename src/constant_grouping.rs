//! GCF v3.6.0 tabular column optimizations for the generic profile:
//! constant-column factoring (SPEC 7.4.7) and value-grouping (SPEC 7.4.8).
//!
//! Constant-column factoring is mandatory canonical and lives in the encoder
//! (`encode_tabular_inner` in generic.rs); the decode side and the opt-in grouped
//! encoder are here. The wire is byte-identical to the Go reference
//! (`constant_grouping.go`).

use crate::decode_generic::{parse_count, parse_tabular_body, reorder_row_by_fields};
use crate::scalar::{
    format_key, format_scalar, is_bare_key, needs_quote, parse_quoted_string, parse_scalar,
    split_respecting_quotes, ScalarValue,
};
use serde_json::{Map, Value};

/// One parsed entry of a tabular field declaration. A plain field has only a
/// name. A constant column (SPEC 7.4.7) carries an unparsed value token after an
/// unquoted "=". A key column (SPEC 7.4.8.1, 10a.1) carries a leading "@".
pub(crate) struct FieldEntry {
    pub name: String,
    pub is_key: bool,
    pub is_const: bool,
    pub const_tok: String,
}

/// Return the byte index just past the closing quote of a quoted string that
/// starts at `s[0]`, or None if unterminated.
fn quoted_string_end(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut escaped = false;
    let mut i = 1;
    while i < bytes.len() {
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if bytes[i] == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

/// Parse a field entry's name and optional "=value" tail. The name is a Section
/// 2a key (bare or quoted); the "=" that introduces a constant value is the first
/// unquoted "=" after the (possibly quoted) name. A None value means the entry is
/// a plain field (no "=").
fn split_name_value(r: &str) -> Result<(String, Option<String>), String> {
    if r.is_empty() {
        return Err("malformed_header_field: empty field entry".into());
    }
    if r.as_bytes()[0] == b'"' {
        let end = quoted_string_end(r).ok_or("unterminated_quote: field name")?;
        let nm = parse_quoted_string(&r[..end])?;
        let after = &r[end..];
        if after.is_empty() {
            return Ok((nm, None));
        }
        if after.as_bytes()[0] == b'=' {
            return Ok((nm, Some(after[1..].to_string())));
        }
        return Err("malformed_header_field: unexpected characters after quoted field name".into());
    }
    if let Some(idx) = r.find('=') {
        let nm = &r[..idx];
        if nm.is_empty() {
            return Err("malformed_header_field: empty field name".into());
        }
        if !is_bare_key(nm) {
            return Err(format!("invalid field name: {}", nm));
        }
        return Ok((nm.to_string(), Some(r[idx + 1..].to_string())));
    }
    if !is_bare_key(r) {
        return Err(format!("invalid field name: {}", r));
    }
    Ok((r.to_string(), None))
}

/// Parse a `{...}` field declaration supporting "@" key markers and "name=value"
/// constant columns. Commas, and the "=" boundary, are parsed respecting quoted
/// names and quoted values (SPEC 7.4.7.2, mirroring 2a.3).
pub(crate) fn parse_field_entries(decl_str: &str) -> Result<Vec<FieldEntry>, String> {
    let bytes = decl_str.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'{' || bytes[bytes.len() - 1] != b'}' {
        return Err(format!("invalid field declaration: {}", decl_str));
    }
    let inner = &decl_str[1..decl_str.len() - 1];
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let raw = split_respecting_quotes(inner, ',');
    let mut entries: Vec<FieldEntry> = Vec::with_capacity(raw.len());
    for r in &raw {
        let mut r = r.trim();
        let mut is_key = false;
        if let Some(rest) = r.strip_prefix('@') {
            is_key = true;
            r = rest;
        }
        let (nm, val) = split_name_value(r)?;
        let (is_const, const_tok) = match val {
            Some(v) => (true, v),
            None => (false, String::new()),
        };
        entries.push(FieldEntry {
            name: nm,
            is_key,
            is_const,
            const_tok,
        });
    }
    let mut seen = std::collections::HashSet::new();
    for e in &entries {
        if !seen.insert(e.name.clone()) {
            return Err(format!("duplicate_field_name: {}", e.name));
        }
    }
    Ok(entries)
}

/// Parse a constant-column value token into a scalar (SPEC 7.4.7.2). The absent
/// marker and empty/attachment tokens are rejected.
pub(crate) fn parse_const_value(tok: &str) -> Result<Value, String> {
    if tok.is_empty() {
        return Err(
            "invalid_const_value: empty constant value (the empty string is always quoted)".into(),
        );
    }
    if tok == "~" {
        return Err(
            "invalid_const_value: absent marker ~ is not valid in a field declaration".into(),
        );
    }
    // Reject only a complete attachment marker, mirroring the encoder's Section 2.4
    // quoting predicate (bare "^", or "^{...}" ending in "}"). A "^{"-prefixed token
    // without a closing "}" (e.g. "^{abc") is not a marker; it is a literal string,
    // and the encoder leaves it bare, so the decoder must accept it as a scalar.
    if is_complete_attachment_marker(tok) {
        return Err("invalid_const_value: attachment marker is not a scalar".into());
    }
    scalar_value_to_value(parse_scalar(tok, false)?)
}

/// Report whether a token is a COMPLETE attachment marker (SPEC 2.4): exactly "^",
/// or "^{...}" with a closing "}" (length >= 3, starts "^{", ends "}"). A bare
/// "^{"-prefix without a closing "}" is a literal scalar, not a marker.
pub(crate) fn is_complete_attachment_marker(tok: &str) -> bool {
    let b = tok.as_bytes();
    tok == "^" || (b.len() >= 3 && b[0] == b'^' && b[1] == b'{' && b[b.len() - 1] == b'}')
}

/// Format a scalar as a constant-column header value (SPEC 7.4.7.2): the Section
/// 2.4 obligation plus quoting when the value contains "}" (the "," case is
/// already covered by `needs_quote`). Null is "-".
pub(crate) fn format_const_value(v: &Value) -> String {
    match v {
        Value::Null => "-".to_string(),
        Value::String(s) => {
            if needs_quote(s) || s.contains('}') {
                crate::scalar::quote_string(s)
            } else {
                s.clone()
            }
        }
        _ => format_scalar(v, '\0'),
    }
}

/// Convert a parsed `ScalarValue` into a `serde_json::Value`, erroring on the
/// tabular-only markers (which must never reach a scalar context).
fn scalar_value_to_value(sv: ScalarValue) -> Result<Value, String> {
    match sv {
        ScalarValue::Null => Ok(Value::Null),
        ScalarValue::Bool(b) => Ok(Value::Bool(b)),
        ScalarValue::Int(i) => Ok(Value::Number(serde_json::Number::from(i))),
        ScalarValue::Float(f) => Ok(Value::Number(
            serde_json::Number::from_f64(f).unwrap_or_else(|| serde_json::Number::from(0)),
        )),
        ScalarValue::Str(s) => Ok(Value::String(s)),
        ScalarValue::Missing => Err("invalid_missing: ~ in non-tabular context".into()),
        ScalarValue::Attachment => {
            Err("invalid_attachment_marker: ^ in non-tabular context".into())
        }
    }
}

/// The top-level group key of a flattened path column (SPEC 7.4.6): Some(top) and
/// true when the name is a valid path (contains ">" with all segments non-empty),
/// mirroring the tabular path-column detection.
fn path_top_level(name: &str) -> Option<String> {
    if !name.contains('>') {
        return None;
    }
    let parts: Vec<&str> = name.split('>').collect();
    if parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    Some(parts[0].to_string())
}

/// Parse a tabular array whose field declaration contains one or more constant
/// columns (SPEC 7.4.7). It parses the rows with the bare (per-record) fields
/// only, then rebuilds each record in declaration order, inserting each constant
/// at its position. Returns the array value and the number of lines consumed
/// including the header.
pub(crate) fn decode_constant_array(
    lines: &[String],
    header_line: usize,
    depth: usize,
    entries: &[FieldEntry],
    count: i64,
) -> Result<(Value, usize), String> {
    let mut bare_fields: Vec<String> = Vec::new();
    let mut const_vals: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    for e in entries {
        if e.is_const {
            let v = parse_const_value(&e.const_tok)?;
            const_vals.insert(e.name.clone(), v);
        } else {
            bare_fields.push(e.name.clone());
        }
    }
    if bare_fields.is_empty() {
        return Err(
            "no_bare_column: every field is constant; a row must carry at least one per-record column".into(),
        );
    }
    let (rows, consumed) = parse_tabular_body(lines, header_line + 1, depth, &bare_fields, count)?;
    if count >= 0 && rows.len() as i64 != count {
        return Err(format!(
            "count_mismatch: declared {}, got {}",
            count,
            rows.len()
        ));
    }

    // Plan the output-key order over all entries, mirroring parse_tabular_body: a
    // bare path column (contains ">") collapses to its top-level key at the first
    // occurrence, a plain field keeps its name, and a constant contributes its name
    // at its position. A record from parse_tabular_body is keyed by these collapsed
    // bare keys, so inserting the constants by this plan (and appending any
    // flatten-fallback extras) reconstructs each record in declaration order
    // without losing nested or attachment fields.
    struct OutKey {
        name: String,
        is_const: bool,
    }
    let mut plan: Vec<OutKey> = Vec::new();
    let mut in_plan: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut seen_group: std::collections::HashSet<String> = std::collections::HashSet::new();
    for e in entries {
        if e.is_const {
            plan.push(OutKey {
                name: e.name.clone(),
                is_const: true,
            });
            in_plan.insert(e.name.clone());
            continue;
        }
        if let Some(top) = path_top_level(&e.name) {
            if seen_group.insert(top.clone()) {
                plan.push(OutKey {
                    name: top.clone(),
                    is_const: false,
                });
                in_plan.insert(top);
            }
            continue;
        }
        plan.push(OutKey {
            name: e.name.clone(),
            is_const: false,
        });
        in_plan.insert(e.name.clone());
    }

    let mut out: Vec<Value> = Vec::with_capacity(rows.len());
    for r in rows {
        let rm = match r {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        let mut nm = Map::new();
        for k in &plan {
            if k.is_const {
                nm.insert(
                    k.name.clone(),
                    const_vals.get(&k.name).cloned().unwrap_or(Value::Null),
                );
                continue;
            }
            if let Some(v) = rm.get(&k.name) {
                nm.insert(k.name.clone(), v.clone());
            }
        }
        // Append any keys the record carries that were not in the plan
        // (flatten-fallback attachments, Section 7.4.6.1.4), in the record's own order.
        for (k, v) in &rm {
            if !in_plan.contains(k) {
                nm.insert(k.clone(), v.clone());
            }
        }
        out.push(Value::Object(nm));
    }
    Ok((Value::Array(out), consumed + 1))
}

/// Parse a Section 2a key (bare or quoted) that occupies the whole of `s`.
fn parse_header_key(s: &str) -> Result<String, String> {
    if s.is_empty() {
        return Err("empty key".into());
    }
    if s.as_bytes()[0] == b'"' {
        let end = quoted_string_end(s).ok_or_else(|| format!("malformed quoted key: {}", s))?;
        if end != s.len() {
            return Err(format!("malformed quoted key: {}", s));
        }
        return parse_quoted_string(s);
    }
    if !is_bare_key(s) {
        return Err(format!("invalid key: {}", s));
    }
    Ok(s.to_string())
}

/// Index of the first "=" outside a quoted string, or None.
fn index_unquoted_eq(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut in_quote = false;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if c == b'\\' && in_quote {
            escaped = true;
            i += 1;
            continue;
        }
        if c == b'"' {
            in_quote = !in_quote;
            i += 1;
            continue;
        }
        if c == b'=' && !in_quote {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Parse a line of the form `{col}={value} [{count}]` (SPEC 7.4.8.3). The value
/// runs from the first unquoted "=" to the final " [" that begins the count.
fn parse_group_subheader(content: &str) -> Result<(String, Value, i64), String> {
    if !content.ends_with(']') {
        return Err("invalid_group_header: subheader missing count bracket".into());
    }
    let cnt_open = content
        .rfind(" [")
        .ok_or("invalid_group_header: subheader missing count bracket")?;
    let count_str = &content[cnt_open + 2..content.len() - 1];
    let n = parse_count(count_str).map_err(|_| format!("invalid_count: {}", count_str))?;
    if n == 0 {
        return Err("invalid_count: a group names at least one record".into());
    }
    let col_eq_val = &content[..cnt_open];
    let eq = index_unquotered_eq_checked(col_eq_val)?;
    let col_name =
        parse_header_key(&col_eq_val[..eq]).map_err(|e| format!("invalid_group_header: {}", e))?;
    let val_tok = &col_eq_val[eq + 1..];
    let v = parse_const_value(val_tok)?;
    Ok((col_name, v, n as i64))
}

/// `index_unquoted_eq` wrapper that errors (rather than returning None) when the
/// subheader carries no "=", keeping the caller's control flow linear.
fn index_unquotered_eq_checked(s: &str) -> Result<usize, String> {
    index_unquoted_eq(s).ok_or_else(|| "invalid_group_header: subheader missing '='".into())
}

/// Parse a value-grouped tabular array (SPEC 7.4.8). `group_clause` is the trimmed
/// text after the field declaration's "}" (beginning with "group="). Returns the
/// array value and the number of lines consumed including the header.
pub(crate) fn decode_grouped_array(
    lines: &[String],
    header_line: usize,
    depth: usize,
    entries: &[FieldEntry],
    group_clause: &str,
    count: i64,
) -> Result<(Value, usize), String> {
    if !group_clause.starts_with("group=") {
        return Err("invalid_group_header: malformed group clause".into());
    }
    let group_col = parse_header_key(group_clause["group=".len()..].trim())
        .map_err(|e| format!("invalid_group_header: {}", e))?;

    let mut key_count = 0;
    for e in entries {
        if e.is_key {
            key_count += 1;
        }
    }
    if key_count != 1 {
        return Err(
            "invalid_group_header: a grouped section requires exactly one @ key column".into(),
        );
    }
    let key_name = entries
        .iter()
        .find(|e| e.is_key)
        .map(|e| e.name.clone())
        .unwrap();

    // Validate the grouping column: present, not the key, not a constant column.
    let group_entry = entries
        .iter()
        .find(|e| e.name == group_col)
        .ok_or_else(|| {
            format!(
                "invalid_group_header: group column {:?} is not a declared field",
                group_col
            )
        })?;
    if group_entry.is_key {
        return Err(format!(
            "invalid_group_header: group column {:?} is the key column",
            group_col
        ));
    }
    if group_entry.is_const {
        return Err(format!(
            "invalid_group_header: group column {:?} is a constant column",
            group_col
        ));
    }

    // Per-record (bare) fields are the non-constant fields other than the grouping
    // column; the key column is included.
    let mut bare_fields: Vec<String> = Vec::new();
    let mut const_vals: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    for e in entries {
        if e.is_const {
            const_vals.insert(e.name.clone(), parse_const_value(&e.const_tok)?);
            continue;
        }
        if e.name == group_col {
            continue;
        }
        bare_fields.push(e.name.clone());
    }

    let indent = "  ".repeat(depth);
    let mut records: Vec<Value> = Vec::new();
    let mut seen_groups: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut seen_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut total: i64 = 0;
    let mut i = header_line + 1;
    while i < lines.len() {
        let mut content = lines[i].as_str();
        if depth > 0 {
            if !content.starts_with(&indent) {
                break;
            }
            content = &content[indent.len()..];
        }
        if content.starts_with("## ") || content.starts_with("##!") {
            break;
        }

        // Subheader: {col}={value} [{count}]
        let (col, group_val, gcount) = parse_group_subheader(content)?;
        if col != group_col {
            return Err(format!(
                "invalid_group_header: subheader column {:?} does not match group column {:?}",
                col, group_col
            ));
        }
        let gkey = scalar_group_key(&group_val);
        if !seen_groups.insert(gkey.clone()) {
            return Err(format!("duplicate_group: {}", gkey));
        }
        i += 1;

        for _ in 0..gcount {
            if i >= lines.len() {
                return Err(format!(
                    "count_mismatch: group {:?} declared {} rows, found fewer",
                    gkey, gcount
                ));
            }
            let mut row_content = lines[i].as_str();
            if depth > 0 {
                if !row_content.starts_with(&indent) {
                    return Err(format!(
                        "count_mismatch: group {:?} declared {} rows, found fewer",
                        gkey, gcount
                    ));
                }
                row_content = &row_content[indent.len()..];
            }
            if row_content.starts_with("## ") || row_content.starts_with("##!") {
                return Err(format!(
                    "count_mismatch: group {:?} declared {} rows, found fewer",
                    gkey, gcount
                ));
            }
            let cells = split_respecting_quotes(row_content, '|');
            if cells.len() != bare_fields.len() {
                return Err(format!(
                    "row_width_mismatch: expected {} fields, got {}",
                    bare_fields.len(),
                    cells.len()
                ));
            }
            let mut bare_vals: std::collections::HashMap<String, Value> =
                std::collections::HashMap::new();
            for (j, f) in bare_fields.iter().enumerate() {
                let cell = &cells[j];
                // Only a complete attachment marker (bare "^" or "^{...}" ending in "}")
                // is forbidden here; a "^{"-prefixed cell without a closing "}" is a
                // literal scalar (Section 7.4 row cell), not an attachment.
                if is_complete_attachment_marker(cell) {
                    return Err(
                        "invalid_group_header: grouped records must not carry attachments".into(),
                    );
                }
                let pv = parse_scalar(cell, true)?;
                if matches!(pv, ScalarValue::Missing) {
                    continue;
                }
                bare_vals.insert(f.clone(), scalar_value_to_value(pv)?);
            }
            let mut nm = Map::new();
            for e in entries {
                if e.name == group_col {
                    nm.insert(e.name.clone(), group_val.clone());
                } else if e.is_const {
                    nm.insert(
                        e.name.clone(),
                        const_vals.get(&e.name).cloned().unwrap_or(Value::Null),
                    );
                } else if let Some(v) = bare_vals.get(&e.name) {
                    nm.insert(e.name.clone(), v.clone());
                }
            }
            let kv = nm.get(&key_name).ok_or_else(|| {
                format!(
                    "invalid_group_header: record missing key column {:?}",
                    key_name
                )
            })?;
            let ks = scalar_group_key(kv);
            if !seen_keys.insert(ks.clone()) {
                return Err(format!("duplicate_key: {}", ks));
            }
            // Reorder keys to the declared field order (parity with the plain tabular
            // path): entries are inserted group/const/bare in a mixed pass above, so
            // normalize to declaration order for a stable, lossless round-trip.
            let nm = reorder_row_by_fields(nm, &entry_names(entries));
            records.push(Value::Object(nm));
            i += 1;
        }
        total += gcount;
    }

    if count >= 0 && total != count {
        return Err(format!("count_mismatch: declared {}, got {}", count, total));
    }
    Ok((Value::Array(records), i - header_line))
}

/// Declared field names in order, for row key reordering.
fn entry_names(entries: &[FieldEntry]) -> Vec<String> {
    entries.iter().map(|e| e.name.clone()).collect()
}

/// Stable string key for set/dedup membership over a scalar value, matching Go's
/// `formatScalar(v, 0)` dedup key (a plain, delimiter-free scalar rendering).
fn scalar_group_key(v: &Value) -> String {
    format_scalar(v, '\0')
}

/// Encode an array of uniform records as a value-grouped keyed set (SPEC 7.4.8):
/// opt-in, never the canonical default. `key_field` is the unique identity column
/// (emitted @-marked); `group_field` is the low-cardinality column the records are
/// clustered by. Other constant columns are factored (SPEC 7.4.7). Returns an error
/// when the array is not a keyed set the grammar can represent: a missing
/// key/group field, a non-unique key, key == group, or any record needing an
/// attachment (nested value), which grouped rows do not carry in this version. The
/// wire is byte-identical to the Go reference `EncodeGenericGrouped`.
pub fn encode_generic_grouped(
    data: &Value,
    key_field: &str,
    group_field: &str,
) -> Result<String, String> {
    let arr = match data {
        Value::Array(a) => a,
        _ => return Err("value-grouping requires a JSON array".into()),
    };
    if arr.is_empty() {
        return Err("value-grouping requires a non-empty array".into());
    }
    if key_field == group_field {
        return Err("value-grouping: key field and group field must differ".into());
    }
    for item in arr {
        if !item.is_object() {
            return Err("value-grouping requires an array of objects".into());
        }
    }
    let fields =
        tabular_fields(arr).ok_or("value-grouping requires an array of objects with fields")?;
    if !fields.iter().any(|f| f == key_field) {
        return Err(format!(
            "value-grouping: key field {:?} not present in the records",
            key_field
        ));
    }
    if !fields.iter().any(|f| f == group_field) {
        return Err(format!(
            "value-grouping: group field {:?} not present in the records",
            group_field
        ));
    }

    let mut key_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for item in arr {
        let obj = item.as_object().unwrap();
        for f in &fields {
            if let Some(val) = obj.get(f) {
                if val.is_object() || val.is_array() {
                    return Err(format!(
                        "value-grouping does not support nested values in this version: field {:?}",
                        f
                    ));
                }
            }
        }
        match obj.get(key_field) {
            None | Some(Value::Null) => {
                return Err(format!(
                    "value-grouping: key field {:?} missing in a record",
                    key_field
                ))
            }
            Some(kv) => {
                let ks = scalar_group_key(kv);
                if !key_seen.insert(ks.clone()) {
                    return Err(format!(
                        "value-grouping: key field {:?} is not unique ({})",
                        key_field, ks
                    ));
                }
            }
        }
    }

    // Constant columns (excluding key and group), factored per SPEC 7.4.7.
    let mut const_val: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if arr.len() >= 2 {
        for f in &fields {
            if f == key_field || f == group_field {
                continue;
            }
            let mut first = String::new();
            let mut first_set = false;
            let mut isc = true;
            for item in arr {
                let obj = item.as_object().unwrap();
                match obj.get(f) {
                    None => {
                        isc = false;
                        break;
                    }
                    Some(val) => {
                        let cv = format_const_value(val);
                        if !first_set {
                            first = cv;
                            first_set = true;
                        } else if cv != first {
                            isc = false;
                            break;
                        }
                    }
                }
            }
            if isc {
                const_val.insert(f.clone(), first);
            }
        }
    }

    let mut header_fields: Vec<String> = Vec::with_capacity(fields.len());
    for f in &fields {
        if f == key_field {
            header_fields.push(format!("@{}", format_key(f)));
        } else if f == group_field {
            header_fields.push(format_key(f));
        } else if let Some(cv) = const_val.get(f) {
            header_fields.push(format!("{}={}", format_key(f), cv));
        } else {
            header_fields.push(format_key(f));
        }
    }

    let mut bare_fields: Vec<String> = Vec::new();
    for f in &fields {
        if f == group_field {
            continue;
        }
        if const_val.contains_key(f) {
            continue;
        }
        bare_fields.push(f.clone());
    }

    let mut group_order: Vec<String> = Vec::new();
    let mut group_members: std::collections::HashMap<String, Vec<&Value>> =
        std::collections::HashMap::new();
    let mut group_val_raw: std::collections::HashMap<String, Value> =
        std::collections::HashMap::new();
    for item in arr {
        let obj = item.as_object().unwrap();
        let gv = obj.get(group_field).cloned().unwrap_or(Value::Null);
        let gk = scalar_group_key(&gv);
        if !group_members.contains_key(&gk) {
            group_order.push(gk.clone());
            group_val_raw.insert(gk.clone(), gv);
        }
        group_members.entry(gk).or_default().push(item);
    }

    let mut out = String::from("GCF profile=generic\n");
    out.push_str(&format!(
        "## [{}]{{{}}} group={}\n",
        arr.len(),
        header_fields.join(","),
        format_key(group_field)
    ));
    for gk in &group_order {
        let members = &group_members[gk];
        let gv_str = scalar_group_key(&group_val_raw[gk]);
        out.push_str(&format!(
            "{}={} [{}]\n",
            format_key(group_field),
            gv_str,
            members.len()
        ));
        for item in members {
            let obj = item.as_object().unwrap();
            let cells: Vec<String> = bare_fields
                .iter()
                .map(|f| match obj.get(f) {
                    None => "~".to_string(),
                    Some(Value::Null) => "-".to_string(),
                    Some(v) => format_scalar(v, '|'),
                })
                .collect();
            out.push_str(&cells.join("|"));
            out.push('\n');
        }
    }
    Ok(out)
}

/// Ordered field union over an array of objects (SPEC 7.4.3 union order). None if
/// any item is not an object or the union is empty. Mirrors the encoder's
/// `tabular_fields` in generic.rs; duplicated here to keep this module's exported
/// grouped encoder self-contained.
fn tabular_fields(arr: &[Value]) -> Option<Vec<String>> {
    if arr.is_empty() {
        return None;
    }
    let mut field_order = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in arr {
        let map = item.as_object()?;
        for k in map.keys() {
            if seen.insert(k.clone()) {
                field_order.push(k.clone());
            }
        }
    }
    if field_order.is_empty() {
        None
    } else {
        Some(field_order)
    }
}
