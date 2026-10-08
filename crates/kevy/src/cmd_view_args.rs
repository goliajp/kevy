//! The VIEW.QUERY / VIEW.COUNT option tail, and the FILTER clauses
//! resolved against the view's ORDER BY index.

use kevy_index::{IndexValue, ValueTest, ViewSpec};

use crate::cmd_index_query::{FilterArg, ST_CLAUSE};
use crate::state::Ctx;

/// `VIEW.QUERY <name> [FILTER …]… [LIMIT n] [CURSOR c] [FIELDS f…]`, or
/// `VIEW.COUNT <name> [FILTER …]…` — FIELDS requires the view to declare
/// VIA (targets are template-derived).
pub(crate) struct QueryArgs {
    pub name: Vec<u8>,
    pub limit: usize,
    pub after: Option<(IndexValue, Vec<u8>)>,
    pub fields: Vec<Vec<u8>>,
    pub filters: Vec<FilterArg>,
}

impl QueryArgs {
    pub(crate) fn parse(argv: &[Vec<u8>]) -> Option<QueryArgs> {
        let paging = !argv.first()?.eq_ignore_ascii_case(b"VIEW.COUNT");
        let name = argv.get(1)?.clone();
        let mut q =
            QueryArgs { name, limit: 100, after: None, fields: Vec::new(), filters: Vec::new() };
        let mut i = 2;
        while i < argv.len() {
            let t = &argv[i];
            if t.eq_ignore_ascii_case(b"FILTER") {
                let (f, next) = crate::cmd_index_query::parse_filter(argv, i)?;
                q.filters.push(f);
                i = next;
            } else if !paging {
                return None;
            } else if t.eq_ignore_ascii_case(b"LIMIT") {
                q.limit = std::str::from_utf8(argv.get(i + 1)?).ok()?.parse().ok()?;
                i += 2;
            } else if t.eq_ignore_ascii_case(b"CURSOR") {
                let raw = argv.get(i + 1)?;
                if raw != b"0" {
                    q.after = crate::cmd_index_query::decode_view_cursor(raw);
                    q.after.as_ref()?;
                }
                i += 2;
            } else if t.eq_ignore_ascii_case(b"FIELDS") {
                q.fields = argv[i + 1..].to_vec();
                if q.fields.is_empty() {
                    return None;
                }
                break;
            } else {
                return None;
            }
        }
        q.limit = q.limit.clamp(1, 10_000);
        Some(q)
    }
}

/// Stored-value positions and the typed test on each.
pub(crate) type Tests = Vec<(usize, ValueTest)>;

/// The filters as stored-value positions and typed tests on the view's
/// `ORDER BY` index, or the ST_CLAUSE chunk explaining why not. `None`
/// when the view is not declared.
pub(crate) fn order_tests(
    ctx: &Ctx<'_>,
    name: &[u8],
    filters: &[FilterArg],
) -> Option<Result<Tests, Vec<u8>>> {
    let spec: ViewSpec = ctx.state.catalogs.view()?.get(name)?.clone();
    if filters.is_empty() {
        return Some(Ok(Vec::new()));
    }
    let icat = ctx.state.catalogs.index()?;
    let (order, _) = icat.get(&spec.order_by)?;
    for f in filters {
        if !order.values().iter().any(|v| v.name == f.field) {
            return Some(Err(not_stored(&spec.order_by, order, &f.field)));
        }
    }
    let now = (kevy_store::now_unix_ms() / 1000) as i64;
    Some(crate::cmd_index_query::filter_tests(order, filters, now))
}

fn not_stored(order_by: &[u8], order: &kevy_index::IndexSpec, field: &[u8]) -> Vec<u8> {
    let stored: Vec<String> =
        order.values().iter().map(|v| String::from_utf8_lossy(&v.name).into_owned()).collect();
    let has = if stored.is_empty() {
        "declares no VALUES".to_owned()
    } else {
        format!("stores: {}", stored.join(", "))
    };
    let mut chunk = vec![ST_CLAUSE];
    chunk.extend_from_slice(
        format!(
            "FILTER names field '{}', which the view's ORDER BY index '{}' does not store — it {has}",
            String::from_utf8_lossy(field),
            String::from_utf8_lossy(order_by),
        )
        .as_bytes(),
    );
    chunk
}
