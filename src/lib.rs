//! SQLite loadable extension backed by TurboVec.
//!
//! `turbovec0` is the recommended writable virtual table. It keeps a warmed
//! `IdMapIndex` and persists it in fixed-size SQLite shadow-table chunks. The
//! scalar BLOB functions remain as a small reference implementation and useful
//! baseline.

mod chunked;

use std::borrow::Cow;
use std::error::Error as StdError;
use std::ffi::{CStr, c_char, c_int};
use std::marker::PhantomData;

use rusqlite::ffi;
use rusqlite::functions::{Aggregate, Context as FunctionContext, FunctionFlags};
use rusqlite::types::{Null, ValueRef};
use rusqlite::vtab::{
    Context, Filters, IndexConstraintOp, IndexInfo, Module, VTab, VTabConfig, VTabConnection,
    VTabCursor,
};
use rusqlite::{Connection, Error, Result};
use turbovec::IdMapIndex;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const TURBOVEC_FORMAT_MAGIC: &[u8; 4] = b"TV8\0";
const TURBOVEC_FORMAT_VERSION: u8 = 8;
const TURBOVEC_FORMAT_REVISION: u8 = 1;
const MODULE_NAME: &CStr = c"turbovec_knn";

const COL_ID: c_int = 0;
const COL_SCORE: c_int = 1;
const COL_INDEX: c_int = 2;
const COL_QUERY: c_int = 3;
const COL_K: c_int = 4;

const PLAN_KNN: c_int = 1;

fn function_error(message: impl Into<String>) -> Error {
    #[derive(Debug)]
    struct Message(String);

    impl std::fmt::Display for Message {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl StdError for Message {}

    Error::UserFunctionError(Box::new(Message(message.into())))
}

fn module_error(message: impl Into<String>) -> Error {
    Error::ModuleError(message.into())
}

fn checked_usize(value: i64, label: &str) -> Result<usize> {
    usize::try_from(value).map_err(|_| function_error(format!("{label} must be non-negative")))
}

fn checked_id(value: i64) -> Result<u64> {
    u64::try_from(value).map_err(|_| function_error("id must be a non-negative SQLite INTEGER"))
}

fn parse_vector(value: ValueRef<'_>) -> Result<Vec<f32>> {
    let vector: Vec<f32> = match value {
        ValueRef::Blob(bytes) => {
            if bytes.len() % size_of::<f32>() != 0 {
                return Err(function_error(format!(
                    "float32 vector BLOB length must be divisible by 4, got {} bytes",
                    bytes.len()
                )));
            }
            bytes
                .chunks_exact(size_of::<f32>())
                .map(|chunk| f32::from_le_bytes(chunk.try_into().expect("four-byte chunk")))
                .collect()
        }
        ValueRef::Text(json) => serde_json::from_slice(json)
            .map_err(|error| function_error(format!("invalid JSON float vector: {error}")))?,
        other => {
            return Err(function_error(format!(
                "vector must be a float32 BLOB or JSON array, got {:?}",
                other.data_type()
            )));
        }
    };
    if let Some((coordinate, value)) = vector
        .iter()
        .enumerate()
        .find(|(_, value)| !value.is_finite() || value.abs() >= 1.0e16)
    {
        return Err(function_error(format!(
            "invalid vector coordinate {coordinate}: {value} must be finite and have magnitude below 1e16"
        )));
    }
    Ok(vector)
}

fn vector_blob(vector: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(std::mem::size_of_val(vector));
    for value in vector {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IndexFormat {
    version: u8,
    revision: u8,
}

fn check_format(bytes: &[u8]) -> std::result::Result<IndexFormat, String> {
    let Some(header) = bytes.get(..5) else {
        return Err("TurboVec index is too short to contain a format header".to_owned());
    };
    let (version, revision) = match &header[..4] {
        b"TV7\0" => (7, 2),
        magic if magic == TURBOVEC_FORMAT_MAGIC => {
            (TURBOVEC_FORMAT_VERSION, TURBOVEC_FORMAT_REVISION)
        }
        _ => {
            return Err(
                "unsupported TurboVec index format; this extension requires format v7 or v8"
                    .to_owned(),
            );
        }
    };
    if header[4] != revision {
        return Err(format!(
            "unsupported TurboVec format v{version} revision {}; \
             this extension requires revision {revision}",
            header[4]
        ));
    }
    Ok(IndexFormat { version, revision })
}

fn load_index(value: ValueRef<'_>) -> Result<IdMapIndex> {
    // TurboVec owns the decoded index. Borrow SQLite's input for the decode
    // instead of duplicating a potentially large serialized image first.
    let ValueRef::Blob(bytes) = value else {
        return Err(function_error("TurboVec index must be a BLOB"));
    };
    check_format(bytes).map_err(function_error)?;
    IdMapIndex::from_bytes(bytes)
        .map_err(|error| function_error(format!("invalid TurboVec index BLOB: {error}")))
}

fn validate_vector_dim(index: &IdMapIndex, vector: &[f32]) -> Result<()> {
    let dim = index
        .dim_opt()
        .ok_or_else(|| function_error("TurboVec index has no committed dimension"))?;
    if vector.len() != dim {
        return Err(function_error(format!(
            "vector has {} dimensions; index requires {dim}",
            vector.len()
        )));
    }
    Ok(())
}

fn version(_ctx: &FunctionContext<'_>) -> Result<&'static str> {
    Ok(VERSION)
}

fn table_info(ctx: &FunctionContext<'_>) -> Result<String> {
    let table: String = ctx.get(0)?;
    let connection = unsafe { ctx.get_connection()? };
    chunked::table_info(&connection, &table)
}

fn f32_blob(ctx: &FunctionContext<'_>) -> Result<Vec<u8>> {
    let vector = parse_vector(ctx.get_raw(0))?;
    Ok(vector_blob(&vector))
}

fn new_index(ctx: &FunctionContext<'_>) -> Result<Vec<u8>> {
    let dim = checked_usize(ctx.get(0)?, "dimensions")?;
    let bit_width = checked_usize(ctx.get(1)?, "bit_width")?;
    let index = IdMapIndex::new(dim, bit_width)
        .map_err(|error| function_error(format!("cannot create TurboVec index: {error}")))?;
    Ok(index.to_bytes())
}

fn add_vector(ctx: &FunctionContext<'_>) -> Result<Vec<u8>> {
    let id = checked_id(ctx.get(1)?)?;
    let vector = parse_vector(ctx.get_raw(2))?;
    let mut index = load_index(ctx.get_raw(0))?;
    validate_vector_dim(&index, &vector)?;
    index
        .add_with_ids(&vector, &[id])
        .map_err(|error| function_error(format!("cannot add vector: {error}")))?;
    Ok(index.to_bytes())
}

fn remove_vector(ctx: &FunctionContext<'_>) -> Result<Vec<u8>> {
    let id = checked_id(ctx.get(1)?)?;
    let mut index = load_index(ctx.get_raw(0))?;
    if !index.remove(id) {
        return Err(function_error(format!("cannot remove unknown id {id}")));
    }
    Ok(index.to_bytes())
}

fn index_len(ctx: &FunctionContext<'_>) -> Result<i64> {
    i64::try_from(load_index(ctx.get_raw(0))?.len())
        .map_err(|_| function_error("index length does not fit in a SQLite INTEGER"))
}

fn index_dim(ctx: &FunctionContext<'_>) -> Result<i64> {
    let dim = load_index(ctx.get_raw(0))?
        .dim_opt()
        .ok_or_else(|| function_error("TurboVec index has no committed dimension"))?;
    i64::try_from(dim).map_err(|_| function_error("index dimension does not fit in an INTEGER"))
}

fn index_bit_width(ctx: &FunctionContext<'_>) -> Result<i64> {
    i64::try_from(load_index(ctx.get_raw(0))?.bit_width())
        .map_err(|_| function_error("bit width does not fit in an INTEGER"))
}

struct BuildAggregate;

struct BuildState {
    index: IdMapIndex,
    dim: usize,
    bit_width: usize,
}

impl Aggregate<BuildState, Vec<u8>> for BuildAggregate {
    fn init(&self, ctx: &mut FunctionContext<'_>) -> Result<BuildState> {
        let dim = checked_usize(ctx.get(0)?, "dimensions")?;
        let bit_width = checked_usize(ctx.get(1)?, "bit_width")?;
        let index = IdMapIndex::new(dim, bit_width)
            .map_err(|error| function_error(format!("cannot create TurboVec index: {error}")))?;
        Ok(BuildState {
            index,
            dim,
            bit_width,
        })
    }

    fn step(&self, ctx: &mut FunctionContext<'_>, state: &mut BuildState) -> Result<()> {
        let dim = checked_usize(ctx.get(0)?, "dimensions")?;
        let bit_width = checked_usize(ctx.get(1)?, "bit_width")?;
        if dim != state.dim || bit_width != state.bit_width {
            return Err(function_error(
                "dimensions and bit_width must be constant within turbovec_build()",
            ));
        }

        let id = checked_id(ctx.get(2)?)?;
        let vector = parse_vector(ctx.get_raw(3))?;
        if vector.len() != state.dim {
            return Err(function_error(format!(
                "vector has {} dimensions; index requires {}",
                vector.len(),
                state.dim
            )));
        }
        state
            .index
            .add_with_ids(&vector, &[id])
            .map_err(|error| function_error(format!("cannot add vector: {error}")))
    }

    fn finalize(
        &self,
        _ctx: &mut FunctionContext<'_>,
        state: Option<BuildState>,
    ) -> Result<Vec<u8>> {
        state
            .map(|state| state.index.to_bytes())
            .ok_or_else(|| function_error("turbovec_build() needs at least one input row"))
    }
}

#[repr(C)]
struct KnnTable {
    base: ffi::sqlite3_vtab,
}

unsafe impl<'vtab> VTab<'vtab> for KnnTable {
    type Aux = ();
    type Cursor = KnnCursor<'vtab>;

    fn connect(
        db: &mut VTabConnection,
        _aux: Option<&Self::Aux>,
        _module_name: &[u8],
        _database_name: &[u8],
        _table_name: &[u8],
        _args: &[&[u8]],
    ) -> Result<(Cow<'static, CStr>, Self)> {
        // Deserializing caller-controlled BLOBs can consume meaningful CPU and
        // memory. Keep this out of schema objects, triggers, and views.
        db.config(VTabConfig::DirectOnly)?;
        Ok((
            Cow::Borrowed(c"CREATE TABLE x(id INTEGER, score REAL, index_blob BLOB HIDDEN, query BLOB HIDDEN, k INTEGER HIDDEN)"),
            Self {
                base: ffi::sqlite3_vtab::default(),
            },
        ))
    }

    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut hidden_constraints = [None; 3];
        for (constraint_index, constraint) in info.constraints().enumerate() {
            if !constraint.is_usable()
                || constraint.operator() != IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ
            {
                continue;
            }
            let slot = match constraint.column() {
                COL_INDEX => Some(0),
                COL_QUERY => Some(1),
                COL_K => Some(2),
                _ => None,
            };
            if let Some(slot) = slot {
                hidden_constraints[slot] = Some(constraint_index);
            }
        }

        if hidden_constraints.iter().any(Option::is_none) {
            return Ok(false);
        }

        for (argument, constraint_index) in hidden_constraints.into_iter().enumerate() {
            let mut usage = info.constraint_usage(constraint_index.expect("checked above"));
            usage.set_argv_index((argument + 1) as c_int);
            usage.set_omit(true);
        }

        let consumes_score_order = info.num_of_order_by() == 1
            && info
                .order_bys()
                .next()
                .is_some_and(|order| order.column() == COL_SCORE && order.is_order_by_desc());
        info.set_order_by_consumed(consumes_score_order);
        info.set_idx_num(PLAN_KNN);
        info.set_estimated_cost(10.0);
        info.set_estimated_rows(10);
        Ok(true)
    }

    fn open(&'vtab mut self) -> Result<Self::Cursor> {
        Ok(KnnCursor::default())
    }
}

#[derive(Default)]
#[repr(C)]
struct KnnCursor<'vtab> {
    base: ffi::sqlite3_vtab_cursor,
    ids: Vec<u64>,
    scores: Vec<f32>,
    k: i64,
    position: usize,
    phantom: PhantomData<&'vtab KnnTable>,
}

unsafe impl VTabCursor for KnnCursor<'_> {
    fn filter(&mut self, idx_num: c_int, _idx_str: Option<&str>, args: &Filters<'_>) -> Result<()> {
        self.ids.clear();
        self.scores.clear();
        self.position = 0;
        if idx_num != PLAN_KNN || args.len() != 3 {
            return Err(module_error(
                "use turbovec_knn(index_blob, query, k) with all three arguments",
            ));
        }

        let query = parse_vector(args.iter().nth(1).expect("three arguments"))?;
        let k_raw: i64 = args.get(2)?;
        let k = usize::try_from(k_raw)
            .map_err(|_| module_error("k must be a non-negative SQLite INTEGER"))?;

        let index = load_index(args.iter().next().expect("three arguments"))
            .map_err(|error| module_error(error.to_string()))?;
        validate_vector_dim(&index, &query).map_err(|error| module_error(error.to_string()))?;
        let results = index
            .try_search(&query, k)
            .map_err(|error| module_error(format!("TurboVec search failed: {error}")))?;
        self.ids = results.ids;
        self.scores = results.scores;
        self.k = k_raw;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.position += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.position >= self.ids.len()
    }

    fn column(&self, ctx: &mut Context, column: c_int) -> Result<()> {
        let Some(&id) = self.ids.get(self.position) else {
            return Err(module_error("cursor is not positioned on a result row"));
        };
        match column {
            COL_ID => ctx.set_result(
                &i64::try_from(id)
                    .map_err(|_| module_error("TurboVec id is too large for a SQLite INTEGER"))?,
            ),
            COL_SCORE => ctx.set_result(&f64::from(self.scores[self.position])),
            COL_K => ctx.set_result(&self.k),
            COL_INDEX | COL_QUERY => ctx.set_result(&Null),
            _ => Err(module_error(format!("unknown result column {column}"))),
        }
    }

    fn rowid(&self) -> Result<i64> {
        i64::try_from(self.position + 1)
            .map_err(|_| module_error("result position does not fit in a SQLite rowid"))
    }
}

fn extension_init(db: Connection) -> Result<bool> {
    let deterministic = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    let pure = deterministic | FunctionFlags::SQLITE_INNOCUOUS;
    let resource_heavy = deterministic | FunctionFlags::SQLITE_DIRECTONLY;

    db.create_scalar_function(c"turbovec_version", 0, pure, version)?;
    db.create_scalar_function(
        c"turbovec_info",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DIRECTONLY,
        table_info,
    )?;
    db.create_scalar_function(c"turbovec_f32", 1, pure, f32_blob)?;
    db.create_scalar_function(c"turbovec_new", 2, resource_heavy, new_index)?;
    db.create_scalar_function(c"turbovec_add", 3, resource_heavy, add_vector)?;
    db.create_scalar_function(c"turbovec_remove", 2, resource_heavy, remove_vector)?;
    db.create_scalar_function(c"turbovec_len", 1, resource_heavy, index_len)?;
    db.create_scalar_function(c"turbovec_dimensions", 1, resource_heavy, index_dim)?;
    db.create_scalar_function(c"turbovec_bit_width", 1, resource_heavy, index_bit_width)?;
    db.create_aggregate_function(c"turbovec_build", 4, resource_heavy, BuildAggregate)?;

    const MODULE: Module<KnnTable> = Module::eponymous_only_module();
    db.create_module(MODULE_NAME, &MODULE, None)?;
    chunked::register(&db)?;
    Ok(false)
}

/// Keep this library mapped until the process exits.
///
/// SQLite unloads a loadable extension when the last connection that loaded it
/// closes. Every search starts TurboVec's rayon worker threads, which keep
/// running code from this library, so on Windows, where `FreeLibrary` unmaps
/// it, they fault. Linux and macOS already keep the library loaded; pinning
/// makes Windows do the same. A failure leaves the old behavior, so it is
/// ignored.
#[cfg(windows)]
fn pin_library() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleExW(
            flags: u32,
            module_name: *const u16,
            module: *mut *mut std::ffi::c_void,
        ) -> i32;
    }
    const GET_MODULE_HANDLE_EX_FLAG_PIN: u32 = 0x1;
    const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x4;
    let mut module = std::ptr::null_mut();
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_PIN | GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
            (pin_library as fn()) as *const u16,
            &mut module,
        );
    }
}

#[cfg(not(windows))]
fn pin_library() {}

/// SQLite's conventional loadable-extension entry point.
///
/// # Safety
///
/// SQLite calls this with a valid connection, error pointer, and API table.
#[cfg(feature = "loadable-entrypoint")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_extension_init(
    db: *mut ffi::sqlite3,
    error_message: *mut *mut c_char,
    api: *mut ffi::sqlite3_api_routines,
) -> c_int {
    pin_library();
    unsafe {
        chunked::initialize_api(api);
        Connection::extension_init2(db, error_message, api, extension_init)
    }
}

/// Named entry point, useful for static linking and explicit loaders.
///
/// # Safety
///
/// SQLite calls this with a valid connection, error pointer, and API table.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_turbovec_init(
    db: *mut ffi::sqlite3,
    error_message: *mut *mut c_char,
    api: *mut ffi::sqlite3_api_routines,
) -> c_int {
    pin_library();
    unsafe {
        chunked::initialize_api(api);
        Connection::extension_init2(db, error_message, api, extension_init)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_and_little_endian_blob_vectors() {
        let expected = vec![1.25, -2.5, 0.0];
        assert_eq!(
            parse_vector(ValueRef::Text(br#"[1.25, -2.5, 0.0]"#)).unwrap(),
            expected
        );

        let blob = vector_blob(&expected);
        assert_eq!(parse_vector(ValueRef::Blob(&blob)).unwrap(), expected);
    }

    #[test]
    fn rejects_invalid_vector_encodings_and_coordinates() {
        assert!(parse_vector(ValueRef::Blob(&[0, 1, 2])).is_err());
        assert!(parse_vector(ValueRef::Integer(1)).is_err());

        let non_finite = vector_blob(&[f32::INFINITY]);
        assert!(parse_vector(ValueRef::Blob(&non_finite)).is_err());

        let oversized = vector_blob(&[1.0e16]);
        assert!(parse_vector(ValueRef::Blob(&oversized)).is_err());
    }

    #[test]
    fn rejects_negative_sizes_and_ids() {
        assert!(checked_usize(-1, "dimensions").is_err());
        assert!(checked_id(-1).is_err());
        assert_eq!(checked_usize(8, "dimensions").unwrap(), 8);
        assert_eq!(checked_id(42).unwrap(), 42);
    }

    #[test]
    fn checks_the_pinned_disk_format_before_deserializing() {
        let bytes = IdMapIndex::new(8, 4).unwrap().to_bytes();
        assert_eq!(&bytes[..4], TURBOVEC_FORMAT_MAGIC);
        assert_eq!(bytes[4], TURBOVEC_FORMAT_REVISION);
        check_format(&bytes).unwrap();

        let mut newer = bytes;
        newer[4] = TURBOVEC_FORMAT_REVISION + 1;
        let message = check_format(&newer).unwrap_err();
        assert!(message.contains("unsupported TurboVec format v8 revision 2"));
        assert!(message.contains("requires revision 1"));
        assert_eq!(
            check_format(b"TV7\0\x02").unwrap(),
            IndexFormat {
                version: 7,
                revision: 2
            }
        );
        assert!(
            check_format(b"TV7\0\x03")
                .unwrap_err()
                .contains("v7 revision 3")
        );
        assert!(check_format(b"TV9\0\x01").is_err());
        assert!(check_format(b"TV8\0").is_err());
    }
}
