//! Reading a DAG through a **Foundation DAG handle** instead of JSON text.
//!
//! When the program that made the DAG lives in the same process (Foundation's
//! Rust core under CPython, next to this kernel's Python binding), writing the
//! DAG as JSON and parsing it again is work for nothing. The producer hands
//! out a small C structure ([`FdnDag`]) instead; [`read`] asks it to replay
//! its nodes into a sink and builds the [`CompilerInputDag`] directly.
//!
//! The handle is the producer's format, not ours: it names no kernel, and any
//! consumer that can call C can read it. The declarations below mirror the
//! producer's (`cadbuildr-foundation`, "DAG handle, version 1"); both sides
//! check [`ABI`].
//!
//! ```c
//! typedef struct { const uint8_t *ptr; size_t len; } fdn_str;   /* UTF-8, valid during the call */
//!
//! typedef struct {
//!     uint32_t tag;       /* FDN_NULL .. FDN_END */
//!     uint32_t reserved;
//!     int64_t  integer;   /* FDN_BOOL (0/1), FDN_INT; item count of FDN_LIST / FDN_DICT */
//!     double   number;    /* FDN_FLOAT */
//!     fdn_str  text;      /* FDN_STRING, FDN_KEY */
//! } fdn_value;
//!
//! typedef struct {
//!     void *ctx;
//!     int32_t (*node_type)(void *ctx, fdn_str name, int64_t type_id);  /* the type registry, first */
//!     int32_t (*node)(void *ctx, fdn_str id, int64_t type_id);         /* then, per node: */
//!     int32_t (*value)(void *ctx, const fdn_value *value);             /*   params, then deps */
//! } fdn_sink;                                                           /* non-zero return stops */
//!
//! typedef struct {
//!     uint32_t abi;       /* 1 */
//!     uint32_t flags;     /* 0 */
//!     const void *ctx;
//!     fdn_str (*root)(const void *ctx);        /* id of the root node */
//!     size_t  (*node_count)(const void *ctx);
//!     int32_t (*emit)(const void *ctx, const fdn_sink *sink);  /* 0, the sink's stop value, or < 0 */
//!     fdn_str (*error)(const void *ctx);       /* why emit returned < 0 */
//! } fdn_dag;
//! ```
//!
//! After `node`, the producer sends two values: the node's `params` and its
//! `deps`, each a dict. A dict is `FDN_DICT`, then `FDN_KEY` and one value per
//! entry, then `FDN_END`; a list is `FDN_LIST`, its items, `FDN_END`. In
//! `deps`, a string that is the id of a node is a reference to it, as in the
//! JSON form.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};

use serde_json::{Map, Number, Value};

use crate::dag::{CompilerInputDag, DagNode};

/// The handle version this reader understands.
pub const ABI: u32 = 1;
/// Name of the `PyCapsule` a Python producer wraps the handle in (what an
/// object's `__fdn_dag__()` returns), NUL-terminated.
pub const CAPSULE_NAME: &[u8] = b"cadbuildr.foundation.dag.v1\0";

pub const FDN_NULL: u32 = 0;
pub const FDN_BOOL: u32 = 1;
pub const FDN_INT: u32 = 2;
pub const FDN_FLOAT: u32 = 3;
pub const FDN_STRING: u32 = 4;
pub const FDN_LIST: u32 = 5;
pub const FDN_DICT: u32 = 6;
pub const FDN_KEY: u32 = 7;
pub const FDN_END: u32 = 8;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FdnStr {
    pub ptr: *const u8,
    pub len: usize,
}

#[repr(C)]
pub struct FdnValue {
    pub tag: u32,
    pub reserved: u32,
    pub integer: i64,
    pub number: f64,
    pub text: FdnStr,
}

#[repr(C)]
pub struct FdnSink {
    pub ctx: *mut c_void,
    pub node_type: unsafe extern "C" fn(ctx: *mut c_void, name: FdnStr, type_id: i64) -> i32,
    pub node: unsafe extern "C" fn(ctx: *mut c_void, id: FdnStr, type_id: i64) -> i32,
    pub value: unsafe extern "C" fn(ctx: *mut c_void, value: *const FdnValue) -> i32,
}

#[repr(C)]
pub struct FdnDag {
    pub abi: u32,
    pub flags: u32,
    pub ctx: *const c_void,
    pub root: unsafe extern "C" fn(ctx: *const c_void) -> FdnStr,
    pub node_count: unsafe extern "C" fn(ctx: *const c_void) -> usize,
    pub emit: unsafe extern "C" fn(ctx: *const c_void, sink: *const FdnSink) -> i32,
    pub error: unsafe extern "C" fn(ctx: *const c_void) -> FdnStr,
}

/// # Safety
/// `s` points at `len` readable bytes (or is empty).
unsafe fn text(s: FdnStr) -> Result<String, String> {
    if s.len == 0 {
        return Ok(String::new());
    }
    if s.ptr.is_null() {
        return Err("the DAG handle sent a null string".to_string());
    }
    let bytes = std::slice::from_raw_parts(s.ptr, s.len);
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| "the DAG handle sent text that is not UTF-8".to_string())
}

enum Open {
    List(Vec<Value>),
    Dict(Map<String, Value>, Option<String>),
}

struct Node {
    id: String,
    type_id: u32,
    params: Option<Value>,
}

#[derive(Default)]
struct Reader {
    dag: BTreeMap<String, DagNode>,
    types: BTreeMap<String, u32>,
    node: Option<Node>,
    open: Vec<Open>,
    error: Option<String>,
}

fn type_id(id: i64) -> Result<u32, String> {
    u32::try_from(id).map_err(|_| format!("node type id {id} is out of range"))
}

impl Reader {
    fn begin(&mut self, id: String, type_id: u32) -> Result<(), String> {
        if self.node.is_some() || !self.open.is_empty() {
            return Err(format!("node {id} starts before the last one ended"));
        }
        self.node = Some(Node {
            id,
            type_id,
            params: None,
        });
        Ok(())
    }

    /// A finished value: into the open container, or the node's params / deps.
    fn put(&mut self, v: Value) -> Result<(), String> {
        match self.open.last_mut() {
            Some(Open::List(items)) => items.push(v),
            Some(Open::Dict(map, key)) => {
                let key = key.take().ok_or("a dict value came without its key")?;
                map.insert(key, v);
            }
            None => {
                let node = self.node.as_mut().ok_or("a value came outside a node")?;
                if !v.is_object() {
                    return Err(format!("node {}: params and deps are dicts", node.id));
                }
                if node.params.is_none() {
                    node.params = Some(v);
                } else {
                    let node = self.node.take().expect("checked above");
                    self.dag.insert(
                        node.id,
                        DagNode {
                            id: None,
                            type_id: node.type_id,
                            deps: v,
                            params: node.params.unwrap_or(Value::Null),
                        },
                    );
                }
            }
        }
        Ok(())
    }

    /// # Safety
    /// `v.text` is readable when the tag carries text.
    unsafe fn value(&mut self, v: &FdnValue) -> Result<(), String> {
        let count = usize::try_from(v.integer).unwrap_or(0).min(1 << 16);
        match v.tag {
            FDN_NULL => self.put(Value::Null),
            FDN_BOOL => self.put(Value::Bool(v.integer != 0)),
            FDN_INT => self.put(Value::Number(v.integer.into())),
            // Not-a-number has no JSON form; the walker reads it as a missing number.
            FDN_FLOAT => self.put(Number::from_f64(v.number).map_or(Value::Null, Value::Number)),
            FDN_STRING => self.put(Value::String(text(v.text)?)),
            FDN_LIST => {
                self.open.push(Open::List(Vec::with_capacity(count)));
                Ok(())
            }
            FDN_DICT => {
                self.open.push(Open::Dict(Map::new(), None));
                Ok(())
            }
            FDN_KEY => match self.open.last_mut() {
                Some(Open::Dict(_, key)) => {
                    *key = Some(text(v.text)?);
                    Ok(())
                }
                _ => Err("a key came outside a dict".to_string()),
            },
            FDN_END => match self.open.pop() {
                Some(Open::List(items)) => self.put(Value::Array(items)),
                Some(Open::Dict(map, None)) => self.put(Value::Object(map)),
                Some(Open::Dict(_, Some(key))) => Err(format!("key {key} has no value")),
                None => Err("an end came with nothing open".to_string()),
            },
            other => Err(format!("unknown value tag {other}")),
        }
    }
}

/// Run `f` on the reader behind `ctx`; a failure (or a panic) is kept for
/// [`read`] and stops the producer.
///
/// # Safety
/// `ctx` is the `Reader` [`read`] passed to the producer.
unsafe fn sink(ctx: *mut c_void, f: impl FnOnce(&mut Reader) -> Result<(), String>) -> i32 {
    let reader = &mut *(ctx as *mut Reader);
    if reader.error.is_some() {
        return 1;
    }
    let outcome = catch_unwind(AssertUnwindSafe(|| f(reader)));
    let reader = &mut *(ctx as *mut Reader);
    match outcome {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => {
            reader.error = Some(e);
            1
        }
        Err(_) => {
            reader.error = Some("reading the DAG handle panicked".to_string());
            1
        }
    }
}

unsafe extern "C" fn on_node_type(ctx: *mut c_void, name: FdnStr, id: i64) -> i32 {
    sink(ctx, |r| {
        r.types.insert(text(name)?, type_id(id)?);
        Ok(())
    })
}

unsafe extern "C" fn on_node(ctx: *mut c_void, id: FdnStr, ty: i64) -> i32 {
    sink(ctx, |r| r.begin(text(id)?, type_id(ty)?))
}

unsafe extern "C" fn on_value(ctx: *mut c_void, value: *const FdnValue) -> i32 {
    sink(ctx, |r| match value.as_ref() {
        Some(v) => r.value(v),
        None => Err("the DAG handle sent a null value".to_string()),
    })
}

/// The DAG behind a handle.
///
/// # Safety
/// `handle` points at a live [`FdnDag`] whose functions follow the contract in
/// the module documentation, and this thread may call them (a Python producer:
/// the GIL is held).
pub unsafe fn read(handle: *const FdnDag) -> Result<CompilerInputDag, String> {
    let dag = handle.as_ref().ok_or("the DAG handle is null")?;
    if dag.abi != ABI {
        return Err(format!(
            "the DAG handle is version {}, this kernel reads version {ABI}",
            dag.abi
        ));
    }
    let mut reader = Reader::default();
    let sink = FdnSink {
        ctx: (&mut reader as *mut Reader).cast(),
        node_type: on_node_type,
        node: on_node,
        value: on_value,
    };
    let status = (dag.emit)(dag.ctx, &sink);
    if let Some(e) = reader.error.take() {
        return Err(e);
    }
    if status != 0 {
        let why = text((dag.error)(dag.ctx)).unwrap_or_default();
        return Err(if why.is_empty() {
            format!("the DAG handle stopped with status {status}")
        } else {
            why
        });
    }
    if reader.node.is_some() || !reader.open.is_empty() {
        return Err("the DAG handle ended inside a node".to_string());
    }
    Ok(CompilerInputDag {
        dag: reader.dag,
        root_node_id: text((dag.root)(dag.ctx))?,
        serializable_nodes: reader.types,
        version: Some("2.0".to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A producer that replays a JSON DAG: what Foundation's core does from
    /// its own structures.
    struct Replay {
        doc: Value,
        root: String,
        error: String,
    }

    unsafe fn send(sink: &FdnSink, tag: u32, integer: i64, number: f64, s: &str) -> i32 {
        let v = FdnValue {
            tag,
            reserved: 0,
            integer,
            number,
            text: FdnStr {
                ptr: s.as_ptr(),
                len: s.len(),
            },
        };
        (sink.value)(sink.ctx, &v)
    }

    unsafe fn send_value(sink: &FdnSink, v: &Value) -> i32 {
        match v {
            Value::Null => send(sink, FDN_NULL, 0, 0.0, ""),
            Value::Bool(b) => send(sink, FDN_BOOL, i64::from(*b), 0.0, ""),
            Value::Number(n) => match n.as_i64() {
                Some(i) => send(sink, FDN_INT, i, 0.0, ""),
                None => send(sink, FDN_FLOAT, 0, n.as_f64().unwrap(), ""),
            },
            Value::String(s) => send(sink, FDN_STRING, 0, 0.0, s),
            Value::Array(items) => {
                let mut status = send(sink, FDN_LIST, items.len() as i64, 0.0, "");
                for item in items {
                    if status == 0 {
                        status = send_value(sink, item);
                    }
                }
                if status == 0 {
                    status = send(sink, FDN_END, 0, 0.0, "");
                }
                status
            }
            Value::Object(map) => {
                let mut status = send(sink, FDN_DICT, map.len() as i64, 0.0, "");
                for (k, item) in map {
                    if status == 0 {
                        status = send(sink, FDN_KEY, 0, 0.0, k);
                    }
                    if status == 0 {
                        status = send_value(sink, item);
                    }
                }
                if status == 0 {
                    status = send(sink, FDN_END, 0, 0.0, "");
                }
                status
            }
        }
    }

    fn fdn(s: &str) -> FdnStr {
        FdnStr {
            ptr: s.as_ptr(),
            len: s.len(),
        }
    }

    unsafe extern "C" fn root(ctx: *const c_void) -> FdnStr {
        let replay = &*(ctx as *const Replay);
        fdn(&replay.root)
    }

    unsafe extern "C" fn node_count(ctx: *const c_void) -> usize {
        let replay = &*(ctx as *const Replay);
        replay.doc["DAG"].as_object().map_or(0, Map::len)
    }

    unsafe extern "C" fn error(ctx: *const c_void) -> FdnStr {
        let replay = &*(ctx as *const Replay);
        fdn(&replay.error)
    }

    unsafe extern "C" fn emit(ctx: *const c_void, sink: *const FdnSink) -> i32 {
        let replay = &*(ctx as *const Replay);
        let sink = &*sink;
        if !replay.error.is_empty() {
            return -1;
        }
        let empty = Map::new();
        for (name, id) in replay.doc["serializableNodes"].as_object().unwrap_or(&empty) {
            let status = (sink.node_type)(sink.ctx, fdn(name), id.as_i64().unwrap());
            if status != 0 {
                return status;
            }
        }
        for (id, node) in replay.doc["DAG"].as_object().unwrap_or(&empty) {
            let mut status = (sink.node)(sink.ctx, fdn(id), node["type"].as_i64().unwrap());
            for field in ["params", "deps"] {
                if status == 0 {
                    let dict = node.get(field).cloned().unwrap_or(Value::Object(Map::new()));
                    status = send_value(sink, &dict);
                }
            }
            if status != 0 {
                return status;
            }
        }
        0
    }

    fn handle(replay: &Replay, abi: u32) -> FdnDag {
        FdnDag {
            abi,
            flags: 0,
            ctx: (replay as *const Replay).cast(),
            root,
            node_count,
            emit,
            error,
        }
    }

    const BOX: &str = r#"{"version":"2.0","rootNodeId":"r","serializableNodes":{"FloatParameter":0,"Extrusion":3},
        "DAG":{"p":{"type":0,"params":{"value":2.5,"n":3,"on":true,"label":"é","none":null,"grid":[[1,2],[3.5,{"k":"v"}]]},"deps":{}},
               "r":{"type":3,"params":{},"deps":{"length":"p","ops":["p","p"]}}}}"#;

    #[test]
    fn a_handle_reads_as_the_json_it_stands_for() {
        let replay = Replay {
            doc: serde_json::from_str(BOX).unwrap(),
            root: "r".to_string(),
            error: String::new(),
        };
        let read = unsafe { read(&handle(&replay, ABI)) }.unwrap();
        let parsed = CompilerInputDag::from_json(BOX).unwrap();
        assert_eq!(read.root_node_id, "r");
        assert_eq!(read.serializable_nodes, parsed.serializable_nodes);
        assert_eq!(read.content_key(), parsed.content_key());
        assert_eq!(read.dag["p"].params, parsed.dag["p"].params);
        assert_eq!(read.dag["r"].deps, parsed.dag["r"].deps);
        // 3 stays an integer, 2.5 a float: the JSON form says so too
        assert!(read.dag["p"].params["n"].is_i64());
        assert!(read.dag["p"].params["value"].is_f64());
    }

    #[test]
    fn another_version_and_a_producer_error_are_refused() {
        let mut replay = Replay {
            doc: serde_json::from_str(BOX).unwrap(),
            root: "r".to_string(),
            error: String::new(),
        };
        let e = unsafe { read(&handle(&replay, ABI + 1)) }.unwrap_err();
        assert!(e.contains("version 2"), "{e}");
        replay.error = "a parameter holds an object that is not data".to_string();
        let e = unsafe { read(&handle(&replay, ABI)) }.unwrap_err();
        assert_eq!(e, "a parameter holds an object that is not data");
        assert!(unsafe { read(std::ptr::null()) }.is_err());
    }

    #[test]
    fn a_broken_stream_is_an_error_not_a_dag() {
        unsafe extern "C" fn half(_ctx: *const c_void, sink: *const FdnSink) -> i32 {
            let sink = &*sink;
            let status = (sink.node)(sink.ctx, fdn("a"), 1);
            if status != 0 {
                return status;
            }
            // deps never come
            send(sink, FDN_DICT, 0, 0.0, "") + send(sink, FDN_END, 0, 0.0, "")
        }
        let replay = Replay {
            doc: Value::Null,
            root: "a".to_string(),
            error: String::new(),
        };
        let mut h = handle(&replay, ABI);
        h.emit = half;
        let e = unsafe { read(&h) }.unwrap_err();
        assert!(e.contains("ended inside a node"), "{e}");
    }
}
