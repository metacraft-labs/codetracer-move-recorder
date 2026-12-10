//! Function attributes read from a compiled Move module (`.mv`).
//!
//! A Sui trace's frames name a function but not its visibility, and the
//! compiler's debug info does not record it either.  The compiled module
//! does: each function definition carries its `Visibility` (private,
//! public or friend; Sui compiles `public(package)` to friend) and its
//! `entry` / `native` flags.  This is the data the VM itself trusts.
//!
//! Only as much of the binary format is decoded as reaching the function
//! definitions takes: the table directory, the identifier and function
//! handle tables, and the function definitions, whose code units are
//! walked instruction by instruction to find where each definition ends.
//! The reader checks itself: the function-definition table must be
//! consumed to its last byte, or the module is rejected rather than
//! misread.

use std::collections::HashMap;

/// A function's visibility as the bytecode records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    Private,
    Public,
    /// `public(friend)`, and in Sui also `public(package)`.
    Friend,
}

impl Visibility {
    /// The word a function attribute event uses for this visibility.
    pub fn label(self) -> &'static str {
        match self {
            Visibility::Private => "private",
            Visibility::Public => "public",
            Visibility::Friend => "friend",
        }
    }
}

/// What the bytecode says about one function definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FunctionAttributes {
    pub visibility: Visibility,
    pub is_entry: bool,
    pub is_native: bool,
}

const MAGIC: [u8; 4] = [0xA1, 0x1C, 0xEB, 0x0B];
/// The magic of a module built for tests (`sui move test` / `build --test`),
/// which a chain refuses to publish.
const UNPUBLISHABLE_MAGIC: [u8; 4] = [0xDE, 0xAD, 0xC0, 0xDE];

const TABLE_MODULE_HANDLES: u8 = 0x1;
const TABLE_FUNCTION_HANDLES: u8 = 0x3;
const TABLE_IDENTIFIERS: u8 = 0x7;
const TABLE_ADDRESS_IDENTIFIERS: u8 = 0x8;
const TABLE_FUNCTION_DEFS: u8 = 0xC;

const FLAG_NATIVE: u8 = 0b010;
const FLAG_ENTRY: u8 = 0b100;

/// A compiled module: who it is and the attributes of every function it
/// defines, by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledModule {
    /// The module's address, 64 lowercase hex digits without `0x`.
    pub address: String,
    pub name: String,
    pub functions: HashMap<String, FunctionAttributes>,
}

/// Read a compiled module's identity and function attributes.
pub fn read_module(bytes: &[u8]) -> Result<CompiledModule, String> {
    if bytes.len() < 8 || (bytes[..4] != MAGIC && bytes[..4] != UNPUBLISHABLE_MAGIC) {
        return Err("not a Move module: bad magic".into());
    }
    // The low 24 bits are the format version; Sui keeps a flavor in the top
    // byte.
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) & 0x00FF_FFFF;
    if !(5..=7).contains(&version) {
        return Err(format!("unsupported bytecode version {version}"));
    }

    let mut header = Reader::new(bytes, 8);
    let mut content_end = 0usize;
    let table_count = header.uleb()?;
    let mut tables: HashMap<u8, (usize, usize)> = HashMap::new();
    for _ in 0..table_count {
        let kind = header.byte()?;
        let offset = header.uleb()? as usize;
        let length = header.uleb()? as usize;
        tables.insert(kind, (offset, length));
        content_end = content_end.max(offset.saturating_add(length));
    }
    let content = header.pos;
    let table = |kind: u8| -> Result<(usize, usize), String> {
        let (offset, length) = tables.get(&kind).copied().unwrap_or((0, 0));
        let start = content
            .checked_add(offset)
            .filter(|s| s.checked_add(length).is_some_and(|e| e <= bytes.len()))
            .ok_or_else(|| format!("table {kind:#x} lies outside the module"))?;
        Ok((start, start + length))
    };

    let identifiers = {
        let (start, end) = table(TABLE_IDENTIFIERS)?;
        let mut r = Reader::new(&bytes[..end], start);
        let mut out = Vec::new();
        while r.pos < end {
            let len = r.uleb()? as usize;
            let text = r.take(len)?;
            out.push(String::from_utf8(text.to_vec()).map_err(|e| e.to_string())?);
        }
        out
    };

    // The module's own handle: its index follows the tables.
    let self_handle = Reader::new(bytes, content + content_end).uleb()? as usize;
    let (address, name) = {
        let (start, end) = table(TABLE_MODULE_HANDLES)?;
        let mut r = Reader::new(&bytes[..end], start);
        let mut handles = Vec::new();
        while r.pos < end {
            handles.push((r.uleb()? as usize, r.uleb()? as usize));
        }
        let (address_index, name_index) = *handles
            .get(self_handle)
            .ok_or("the module's own handle is missing")?;
        let (start, end) = table(TABLE_ADDRESS_IDENTIFIERS)?;
        let at = start + 32 * address_index;
        if at + 32 > end {
            return Err("the module's address is missing".into());
        }
        let address: String = bytes[at..at + 32]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let name = identifiers
            .get(name_index)
            .cloned()
            .ok_or("the module's name is missing")?;
        (address, name)
    };

    // Function handle -> its name.
    let handle_names = {
        let (start, end) = table(TABLE_FUNCTION_HANDLES)?;
        let mut r = Reader::new(&bytes[..end], start);
        let mut out = Vec::new();
        while r.pos < end {
            let _module = r.uleb()?;
            let name = r.uleb()? as usize;
            let _parameters = r.uleb()?;
            let _returns = r.uleb()?;
            let type_parameters = r.uleb()? as usize;
            r.take(type_parameters)?; // one ability set byte each
            out.push(
                identifiers
                    .get(name)
                    .cloned()
                    .ok_or("function handle names a missing identifier")?,
            );
        }
        out
    };

    let (start, end) = table(TABLE_FUNCTION_DEFS)?;
    let mut r = Reader::new(&bytes[..end], start);
    let mut out = HashMap::new();
    while r.pos < end {
        let handle = r.uleb()? as usize;
        let visibility = match r.byte()? {
            0 => Visibility::Private,
            1 => Visibility::Public,
            3 => Visibility::Friend,
            other => return Err(format!("unknown visibility {other}")),
        };
        let flags = r.byte()?;
        let acquires = r.uleb()?;
        for _ in 0..acquires {
            r.uleb()?;
        }
        let is_native = flags & FLAG_NATIVE != 0;
        if !is_native {
            skip_code_unit(&mut r, version)?;
        }
        let name = handle_names
            .get(handle)
            .cloned()
            .ok_or("function definition names a missing handle")?;
        out.insert(
            name,
            FunctionAttributes {
                visibility,
                is_entry: flags & FLAG_ENTRY != 0,
                is_native,
            },
        );
    }
    if r.pos != end {
        return Err("function definitions overrun their table".into());
    }
    Ok(CompiledModule {
        address,
        name,
        functions: out,
    })
}

/// Skip a code unit: its locals signature, its instructions and, from
/// version 7, its jump tables.
fn skip_code_unit(r: &mut Reader, version: u32) -> Result<(), String> {
    r.uleb()?; // locals signature
    let count = r.uleb()?;
    for _ in 0..count {
        skip_instruction(r)?;
    }
    if version >= 7 {
        let tables = r.uleb()?;
        for _ in 0..tables {
            r.uleb()?; // the enum the table switches on
            let offsets = r.uleb()?;
            // The table's kind: 0x01 is a full table, one code offset per
            // variant, and the only kind there is.
            match r.byte()? {
                0x01 => {}
                other => return Err(format!("unknown jump table kind {other:#x}")),
            }
            for _ in 0..offsets {
                r.uleb()?;
            }
        }
    }
    Ok(())
}

/// Skip one instruction: its opcode and its operands.
fn skip_instruction(r: &mut Reader) -> Result<(), String> {
    let op = r.byte()?;
    match op {
        // No operands: pop, ret, ld_true/false, read/write_ref, arithmetic,
        // logic and comparison, abort, nop, freeze_ref, shl/shr, casts.
        0x01
        | 0x02
        | 0x08
        | 0x09
        | 0x14..=0x28
        | 0x2E
        | 0x2F
        | 0x30
        | 0x33..=0x35
        | 0x4B..=0x4D => {}
        // One uleb operand: branches (code offset), ld_const, local
        // indices, field / function / struct / signature / variant indices.
        0x03..=0x05
        | 0x07
        | 0x0A..=0x13
        | 0x29..=0x2D
        | 0x36..=0x3F
        | 0x41..=0x45
        | 0x47
        | 0x4E..=0x56 => {
            r.uleb()?;
        }
        0x06 => {
            r.take(8)?; // ld_u64
        }
        0x31 => {
            r.take(1)?; // ld_u8
        }
        0x32 => {
            r.take(16)?; // ld_u128
        }
        0x48 => {
            r.take(2)?; // ld_u16
        }
        0x49 => {
            r.take(4)?; // ld_u32
        }
        0x4A => {
            r.take(32)?; // ld_u256
        }
        // vec_pack / vec_unpack: element signature and a u64 count.
        0x40 | 0x46 => {
            r.uleb()?;
            r.take(8)?;
        }
        other => return Err(format!("unknown opcode {other:#x}")),
    }
    Ok(())
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8], pos: usize) -> Self {
        Reader { bytes, pos }
    }

    fn byte(&mut self) -> Result<u8, String> {
        let b = *self.bytes.get(self.pos).ok_or("unexpected end of module")?;
        self.pos += 1;
        Ok(b)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&e| e <= self.bytes.len())
            .ok_or("unexpected end of module")?;
        let out = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn uleb(&mut self) -> Result<u64, String> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            value |= u64::from(b & 0x7F) << shift;
            if b & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err("uleb128 longer than 64 bits".into())
    }
}
