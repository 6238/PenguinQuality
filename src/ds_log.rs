//! Errors the Driver Station recorded in its own log (`FIRST_DS_*.wpilog`).
//!
//! `DriverStation.reportError`/`reportWarning`, WPILib, vendor libraries (Phoenix 6 CAN
//! errors), and crash traces all reach the Driver Station, which logs them as protobuf:
//! `DS:/Dscomm/Console/ErrorInfo` (`mrc.proto.ProtobufErrorInfoTimestamp`) and
//! `DS:/Dscomm/Console/ProgramCrashInfo`. Field numbers come from the `MrcComm.proto`
//! descriptor the log carries; the numbers seen in 2026 logs are the fallback.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub const ERROR_ENTRY: &str = "DS:/Dscomm/Console/ErrorInfo";
pub const CRASH_ENTRY: &str = "DS:/Dscomm/Console/ProgramCrashInfo";

/// One error, warning, or crash the Driver Station logged.
#[derive(Debug, Clone, PartialEq)]
pub struct DsError {
    /// Log timestamp, microseconds.
    pub ts: u64,
    /// True for errors and crashes, false for warnings and info.
    pub is_error: bool,
    pub crash: bool,
    pub code: i32,
    pub details: String,
    pub location: String,
    pub call_stack: String,
    /// The Driver Station folds repeats into one entry with a count.
    pub occurrences: u32,
    /// The robot's own timestamp and sequence number for the entry, to drop the copies a
    /// second log file may hold.
    pub robot_ts: u64,
    pub seq: u32,
}

/// A Driver Station log's errors and where its clock starts.
#[derive(Debug, Clone, PartialEq)]
pub struct DsLog {
    /// Log time when the file was opened (its first entry-start record). Driver Station log
    /// timestamps run on one clock across files, so this, not the smallest timestamp, lines
    /// up with the file name's time.
    pub base_ts: u64,
    /// Entries logged after `base_ts`, in log order. Older ones belong to the previous file.
    pub errors: Vec<DsError>,
}

pub fn read(path: &Path) -> Result<DsLog> {
    let bytes = fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    parse(&bytes)
}

// --- protobuf wire format ----------------------------------------------------

#[derive(Debug)]
enum Wire<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed,
}

fn varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let mut out = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *b.get(*i)?;
        *i += 1;
        out |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(out);
        }
    }
    None
}

/// Every field in a message as (number, value). Stops at the first malformed field.
fn fields(b: &[u8]) -> Vec<(u32, Wire<'_>)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let Some(key) = varint(b, &mut i) else { break };
        let num = (key >> 3) as u32;
        let value = match key & 7 {
            0 => match varint(b, &mut i) {
                Some(v) => Wire::Varint(v),
                None => break,
            },
            1 => {
                i += 8;
                Wire::Fixed
            }
            2 => {
                let Some(len) = varint(b, &mut i) else { break };
                let end = i.saturating_add(len as usize);
                let Some(slice) = b.get(i..end) else { break };
                i = end;
                Wire::Bytes(slice)
            }
            5 => {
                i += 4;
                Wire::Fixed
            }
            _ => break,
        };
        if i > b.len() {
            break;
        }
        out.push((num, value));
    }
    out
}

fn get_bytes<'a>(f: &[(u32, Wire<'a>)], num: u32) -> Option<&'a [u8]> {
    f.iter().rev().find_map(|(n, v)| match v {
        Wire::Bytes(b) if *n == num => Some(*b),
        _ => None,
    })
}

fn get_varint(f: &[(u32, Wire<'_>)], num: u32) -> Option<u64> {
    f.iter().rev().find_map(|(n, v)| match v {
        Wire::Varint(x) if *n == num => Some(*x),
        _ => None,
    })
}

fn get_text(f: &[(u32, Wire<'_>)], num: u32) -> String {
    get_bytes(f, num)
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default()
}

/// SystemCore HAL's live Netcomm messages (MrcComm.proto). The DS log adds
/// a timestamp envelope to ErrorInfo, the HAL publishes it directly.
pub(crate) fn console_text(bytes: &[u8], error: bool) -> Option<String> {
    let f = fields(bytes);
    if !error {
        return String::from_utf8(get_bytes(&f, 1)?.to_vec())
            .ok()
            .map(|line| format!("{line}\n"));
    }
    if get_varint(&f, 1) != Some(1) {
        return None;
    }
    Some(format!(
        "Error at {}: {}\n",
        get_text(&f, 4),
        get_text(&f, 3)
    ))
}

#[test]
fn native_systemcore_console_decodes_direct_hal_messages() {
    assert_eq!(
        console_text(b"\x0a\x05hello", false).as_deref(),
        Some("hello\n")
    );
    let error = b"\x08\x01\x1a\x04oops\x22\x05drive";
    assert_eq!(
        console_text(error, true).as_deref(),
        Some("Error at drive: oops\n")
    );
    assert!(console_text(b"\x08\x00\x1a\x04oops", true).is_none());
    assert!(console_text(b"", false).is_none());
}

// --- schema ------------------------------------------------------------------

/// protobuf field type numbers that use zigzag encoding.
const TYPE_SINT32: u64 = 17;
const TYPE_SINT64: u64 = 18;

#[derive(Debug, Clone, Copy)]
struct Field {
    number: u32,
    ty: u64,
}

/// message name (no package) -> field name -> number and type.
#[derive(Debug, Default)]
struct Schema(HashMap<String, HashMap<String, Field>>);

impl Schema {
    /// Read a `FileDescriptorProto`, including nested messages.
    fn add_file(&mut self, fd: &[u8]) {
        for (n, v) in fields(fd) {
            if let (4, Wire::Bytes(msg)) = (n, v) {
                self.add_message(msg);
            }
        }
    }

    fn add_message(&mut self, msg: &[u8]) {
        let f = fields(msg);
        let name = get_text(&f, 1);
        let mut out = HashMap::new();
        for (n, v) in &f {
            match (n, v) {
                (2, Wire::Bytes(field)) => {
                    let ff = fields(field);
                    if let Some(number) = get_varint(&ff, 3) {
                        out.insert(
                            get_text(&ff, 1),
                            Field {
                                number: number as u32,
                                ty: get_varint(&ff, 5).unwrap_or(0),
                            },
                        );
                    }
                }
                (3, Wire::Bytes(nested)) => self.add_message(nested),
                _ => {}
            }
        }
        self.0.insert(name, out);
    }

    /// The field's number and type, or the fallback when the log has no descriptor for it.
    fn field(&self, message: &str, name: &str, fallback: Field) -> Field {
        self.0
            .get(message)
            .and_then(|m| m.get(name))
            .copied()
            .unwrap_or(fallback)
    }
}

fn fallback(number: u32, ty: u64) -> Field {
    Field { number, ty }
}

fn signed(raw: u64, ty: u64) -> i32 {
    if ty == TYPE_SINT32 || ty == TYPE_SINT64 {
        ((raw >> 1) as i64 ^ -((raw & 1) as i64)) as i32
    } else {
        raw as i64 as i32
    }
}

// --- wpilog ------------------------------------------------------------------

fn le(b: &[u8]) -> u64 {
    b.iter()
        .rev()
        .fold(0u64, |acc, &x| (acc << 8) | u64::from(x))
}

/// Raw payloads of the entries we care about, plus every schema descriptor.
struct Raw {
    errors: Vec<(u64, Vec<u8>)>,
    crashes: Vec<(u64, Vec<u8>)>,
    schemas: Vec<Vec<u8>>,
    /// Smallest timestamp of an entry-start record.
    base_ts: Option<u64>,
}

fn read_records(bytes: &[u8]) -> Result<Raw> {
    if bytes.len() < 12 || &bytes[0..6] != b"WPILOG" {
        return Err("not a WPILOG file".into());
    }
    let extra = u32::from_le_bytes(bytes[8..12].try_into()?) as usize;
    let mut pos = 12 + extra;
    #[derive(PartialEq)]
    enum Want {
        Error,
        Crash,
        Schema,
    }
    let mut ids: HashMap<u32, Want> = HashMap::new();
    let mut raw = Raw {
        errors: Vec::new(),
        crashes: Vec::new(),
        schemas: Vec::new(),
        base_ts: None,
    };
    while pos < bytes.len() {
        let hb = bytes[pos];
        pos += 1;
        let il = (hb & 3) as usize + 1;
        let pl = ((hb >> 2) & 3) as usize + 1;
        let tl = ((hb >> 4) & 7) as usize + 1;
        if pos + il + pl + tl > bytes.len() {
            break;
        }
        let id = le(&bytes[pos..pos + il]) as u32;
        pos += il;
        let size = le(&bytes[pos..pos + pl]) as usize;
        pos += pl;
        let ts = le(&bytes[pos..pos + tl]);
        pos += tl;
        let Some(payload) = bytes.get(pos..pos + size) else {
            break;
        };
        pos += size;
        if id == 0 {
            // Control record: 0 = start an entry
            if payload.first() != Some(&0) || payload.len() < 9 {
                continue;
            }
            raw.base_ts = Some(raw.base_ts.map_or(ts, |b| b.min(ts)));
            let entry = u32::from_le_bytes(payload[1..5].try_into()?);
            let mut o = 5;
            let mut text = || -> Option<String> {
                let len = u32::from_le_bytes(payload.get(o..o + 4)?.try_into().ok()?) as usize;
                o += 4;
                let s = String::from_utf8_lossy(payload.get(o..o + len)?).into_owned();
                o += len;
                Some(s)
            };
            let (Some(name), Some(ty)) = (text(), text()) else {
                continue;
            };
            let want = if name == ERROR_ENTRY {
                Some(Want::Error)
            } else if name == CRASH_ENTRY {
                Some(Want::Crash)
            } else if ty == "proto:FileDescriptorProto" {
                Some(Want::Schema)
            } else {
                None
            };
            match want {
                Some(w) => {
                    ids.insert(entry, w);
                }
                None => {
                    ids.remove(&entry);
                }
            }
            continue;
        }
        match ids.get(&id) {
            Some(Want::Error) => raw.errors.push((ts, payload.to_vec())),
            Some(Want::Crash) => raw.crashes.push((ts, payload.to_vec())),
            Some(Want::Schema) => raw.schemas.push(payload.to_vec()),
            None => {}
        }
    }
    Ok(raw)
}

/// Errors, warnings, and crashes in a Driver Station wpilog, in log order.
pub fn parse(bytes: &[u8]) -> Result<DsLog> {
    let raw = read_records(bytes)?;
    let mut schema = Schema::default();
    for fd in &raw.schemas {
        schema.add_file(fd);
    }
    const STAMPED: &str = "ProtobufErrorInfoTimestamp";
    const INFO: &str = "ProtobufErrorInfo";
    const CRASH_STAMPED: &str = "ProtobufProgramCrashInfoTimestamp";
    const CRASH: &str = "ProtobufProgramCrashInfo";
    let s_info = schema.field(STAMPED, "ErrorInfo", fallback(1, 11));
    let s_occ = schema.field(STAMPED, "NumOccurrences", fallback(4, 5));
    let s_ts = schema.field(STAMPED, "Timestamp", fallback(2, 4));
    let s_seq = schema.field(STAMPED, "SequenceNumber", fallback(3, 5));
    let c_ts = schema.field(CRASH_STAMPED, "Timestamp", fallback(2, 4));
    let i_err = schema.field(INFO, "IsError", fallback(1, 8));
    let i_code = schema.field(INFO, "ErrorCode", fallback(2, TYPE_SINT32));
    let i_det = schema.field(INFO, "Details", fallback(3, 9));
    let i_loc = schema.field(INFO, "Location", fallback(4, 9));
    let i_stack = schema.field(INFO, "CallStack", fallback(5, 9));
    let c_info = schema.field(CRASH_STAMPED, "ProgramCrashInfo", fallback(1, 11));
    let c_det = schema.field(CRASH, "Details", fallback(3, 9));
    let c_loc = schema.field(CRASH, "Location", fallback(4, 9));
    let c_stack = schema.field(CRASH, "CallStack", fallback(5, 9));

    let mut out = Vec::new();
    for (ts, payload) in &raw.errors {
        let top = fields(payload);
        let info = fields(get_bytes(&top, s_info.number).unwrap_or(&[]));
        out.push(DsError {
            ts: *ts,
            is_error: get_varint(&info, i_err.number).unwrap_or(0) != 0,
            crash: false,
            code: get_varint(&info, i_code.number)
                .map(|v| signed(v, i_code.ty))
                .unwrap_or(0),
            details: get_text(&info, i_det.number),
            location: get_text(&info, i_loc.number),
            call_stack: get_text(&info, i_stack.number),
            occurrences: get_varint(&top, s_occ.number).unwrap_or(1).max(1) as u32,
            robot_ts: get_varint(&top, s_ts.number).unwrap_or(0),
            seq: get_varint(&top, s_seq.number).unwrap_or(0) as u32,
        });
    }
    for (ts, payload) in &raw.crashes {
        let top = fields(payload);
        let info = fields(get_bytes(&top, c_info.number).unwrap_or(&[]));
        out.push(DsError {
            ts: *ts,
            is_error: true,
            crash: true,
            code: 0,
            details: get_text(&info, c_det.number),
            location: get_text(&info, c_loc.number),
            call_stack: get_text(&info, c_stack.number),
            occurrences: 1,
            robot_ts: get_varint(&top, c_ts.number).unwrap_or(0),
            seq: 0,
        });
    }
    let base_ts = raw.base_ts.unwrap_or(0);
    out.retain(|e| e.ts >= base_ts);
    out.sort_by_key(|e| e.ts);
    Ok(DsLog {
        base_ts,
        errors: out,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn put_varint(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                return;
            }
            out.push(b | 0x80);
        }
    }

    fn pb_varint(out: &mut Vec<u8>, num: u32, v: u64) {
        put_varint(out, u64::from(num) << 3);
        put_varint(out, v);
    }

    fn pb_bytes(out: &mut Vec<u8>, num: u32, b: &[u8]) {
        put_varint(out, (u64::from(num) << 3) | 2);
        put_varint(out, b.len() as u64);
        out.extend_from_slice(b);
    }

    /// One `ProtobufErrorInfoTimestamp` payload, 2026 field numbers.
    pub(crate) fn error_payload(
        is_error: bool,
        code: i32,
        details: &str,
        location: &str,
    ) -> Vec<u8> {
        let mut info = Vec::new();
        pb_varint(&mut info, 1, u64::from(is_error));
        pb_varint(&mut info, 2, ((code << 1) ^ (code >> 31)) as u32 as u64);
        pb_bytes(&mut info, 3, details.as_bytes());
        pb_bytes(&mut info, 4, location.as_bytes());
        let mut top = Vec::new();
        pb_bytes(&mut top, 1, &info);
        pb_varint(&mut top, 2, 123);
        pb_varint(&mut top, 4, 3);
        top
    }

    fn record(out: &mut Vec<u8>, id: u32, ts: u64, payload: &[u8]) {
        out.push(0b0111_1111); // 4-byte id, 4-byte size, 8-byte timestamp
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&ts.to_le_bytes());
        out.extend_from_slice(payload);
    }

    fn start(out: &mut Vec<u8>, id: u32, name: &str, ty: &str) {
        let mut p = vec![0u8];
        p.extend_from_slice(&id.to_le_bytes());
        for s in [name, ty, ""] {
            p.extend_from_slice(&(s.len() as u32).to_le_bytes());
            p.extend_from_slice(s.as_bytes());
        }
        record(out, 0, 0, &p);
    }

    /// A Driver Station wpilog holding `errors` as (ts, payload).
    pub(crate) fn ds_wpilog(errors: &[(u64, Vec<u8>)]) -> Vec<u8> {
        let mut out = b"WPILOG".to_vec();
        out.extend_from_slice(&0x0100u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        start(
            &mut out,
            7,
            ERROR_ENTRY,
            "proto:mrc.proto.ProtobufErrorInfoTimestamp",
        );
        start(&mut out, 8, "DS:/Other", "string");
        record(&mut out, 8, 5, b"not an error");
        for (ts, p) in errors {
            record(&mut out, 7, *ts, p);
        }
        out
    }

    #[test]
    fn decodes_errors_with_fallback_field_numbers() {
        let log = ds_wpilog(&[
            (
                10,
                error_payload(
                    true,
                    -1003,
                    "CAN frame not received/too-stale.",
                    "Talon FX 59",
                ),
            ),
            (20, error_payload(false, 1, "Watchdog not fed", "")),
        ]);
        let errors = parse(&log).unwrap().errors;
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0].code, -1003);
        assert!(errors[0].is_error && !errors[0].crash);
        assert_eq!(errors[0].location, "Talon FX 59");
        assert_eq!(errors[0].occurrences, 3);
        assert!(!errors[1].is_error);
        assert_eq!(errors[1].ts, 20);
        assert_eq!(errors[0].robot_ts, 123);
    }

    #[test]
    fn clock_starts_at_the_first_entry_start_not_the_smallest_timestamp() {
        // Entries start at 1000 s; one stray retained value carries an old time.
        let mut log = b"WPILOG".to_vec();
        log.extend_from_slice(&0x0100u16.to_le_bytes());
        log.extend_from_slice(&0u32.to_le_bytes());
        let mut p = vec![0u8];
        p.extend_from_slice(&7u32.to_le_bytes());
        for s in [
            ERROR_ENTRY,
            "proto:mrc.proto.ProtobufErrorInfoTimestamp",
            "",
        ] {
            p.extend_from_slice(&(s.len() as u32).to_le_bytes());
            p.extend_from_slice(s.as_bytes());
        }
        record(&mut log, 0, 1_000_000_000, &p);
        record(&mut log, 7, 5, &error_payload(true, 1, "old", ""));
        record(
            &mut log,
            7,
            1_002_000_000,
            &error_payload(true, 1, "new", ""),
        );
        let ds = parse(&log).unwrap();
        assert_eq!(ds.base_ts, 1_000_000_000);
        assert_eq!(ds.errors.len(), 1);
        assert_eq!(ds.errors[0].details, "new");
    }

    #[test]
    fn schema_overrides_field_numbers() {
        // A descriptor that moves ErrorCode to field 9 as a plain int32.
        let mut field = Vec::new();
        pb_bytes(&mut field, 1, b"ErrorCode");
        pb_varint(&mut field, 3, 9);
        pb_varint(&mut field, 5, 5);
        let mut msg = Vec::new();
        pb_bytes(&mut msg, 1, b"ProtobufErrorInfo");
        pb_bytes(&mut msg, 2, &field);
        let mut fd = Vec::new();
        pb_bytes(&mut fd, 4, &msg);
        let mut schema = Schema::default();
        schema.add_file(&fd);
        let f = schema.field("ProtobufErrorInfo", "ErrorCode", fallback(2, TYPE_SINT32));
        assert_eq!((f.number, f.ty), (9, 5));
        assert_eq!(signed((-5i64) as u64, f.ty), -5);
        assert_eq!(signed(9, TYPE_SINT32), -5);
    }

    #[test]
    fn rejects_non_wpilog() {
        assert!(parse(b"nope").is_err());
    }
}
