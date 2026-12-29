//! Private, versioned page format. All integers are unsigned LEB128.
use super::*;
use std::io::{Error, ErrorKind, Result};

pub(super) const PAGE: usize = 64 * 1024;
pub(super) fn bad() -> Error {
    Error::new(ErrorKind::InvalidData, "invalid object checkpoint")
}

pub(super) fn pack(raw: &[u8], level: i32) -> Result<Vec<u8>> {
    if raw.len() > PAGE {
        return Err(bad());
    }
    // SAFETY: the two slices are live and disjoint, and both lengths are
    // passed verbatim. Zstd errors encode lengths larger than our buffer.
    unsafe {
        let mut data = vec![0; zstd_sys::ZSTD_compressBound(raw.len())];
        let n = zstd_sys::ZSTD_compress(
            data.as_mut_ptr().cast(),
            data.len(),
            raw.as_ptr().cast(),
            raw.len(),
            level,
        );
        if n > data.len() {
            return Err(bad());
        }
        data.truncate(n);
        Ok(data)
    }
}
pub(super) fn unpack(data: &[u8], len: usize) -> Result<Box<[u8]>> {
    if len > PAGE || data.len() > PAGE + 1024 {
        return Err(bad());
    }
    let mut out = vec![0; len].into_boxed_slice();
    // SAFETY: both buffers have the specified sizes. Never allocate from
    // a frame's advertised content size.
    let n = unsafe {
        zstd_sys::ZSTD_decompress(
            out.as_mut_ptr().cast(),
            len,
            data.as_ptr().cast(),
            data.len(),
        )
    };
    if n != len {
        return Err(bad());
    }
    Ok(out)
}

pub(super) fn put(b: &mut Vec<u8>, mut n: u64) {
    while n >= 128 {
        b.push(n as u8 | 128);
        n >>= 7;
    }
    b.push(n as u8);
}
pub(super) struct Input<'a>(pub &'a [u8]);
impl<'a> Input<'a> {
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n).ok_or_else(bad)?;
        self.0 = tail;
        Ok(head)
    }
    pub fn fixed<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into().unwrap())
    }
    pub fn num(&mut self) -> Result<u64> {
        let mut v = 0;
        for s in (0..64).step_by(7) {
            let b = self.take(1)?[0];
            if s == 63 && b > 1 {
                return Err(bad());
            }
            v |= ((b & 127) as u64) << s;
            if b < 128 {
                return Ok(v);
            }
        }
        Err(bad())
    }
    pub fn count(&mut self, max: usize) -> Result<usize> {
        let n = self.num()?;
        if n > max as u64 {
            return Err(bad());
        }
        Ok(n as usize)
    }
    pub fn done(&self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(bad())
        }
    }
}

const LETTERS: &[u8; 16] = b"WTYUIAHXVMEKBSZN";
pub(super) trait Key: Copy + Ord {
    const DIAMOND: bool;
    fn code(self) -> u64;
    fn key(n: u64) -> Result<Self>;
}
impl Key for DiamondName {
    const DIAMOND: bool = true;
    fn code(self) -> u64 {
        self.as_ref().iter().fold(0, |v, b| {
            v * 16 + LETTERS.iter().position(|a| a == b).unwrap() as u64
        })
    }
    fn key(n: u64) -> Result<Self> {
        if n >= 1 << 24 {
            return Err(bad());
        }
        Ok(Self::from(std::array::from_fn(|i| {
            LETTERS[((n >> (20 - 4 * i)) & 15) as usize]
        })))
    }
}
impl Key for u64 {
    const DIAMOND: bool = false;
    fn code(self) -> u64 {
        self
    }
    fn key(n: u64) -> Result<Self> {
        Ok(n)
    }
}

const KINDS: [Kind; 13] = [
    Kind::Mint,
    Kind::Transfer,
    Kind::Directed,
    Kind::Delivery,
    Kind::EscrowIn,
    Kind::EscrowOut,
    Kind::Burn,
    Kind::Issue,
    Kind::Push,
    Kind::Clean,
    Kind::Edit,
    Kind::Move,
    Kind::Drop,
];

// Page-local address ids need no global resident dictionary. First occurrence
// carries the 21-byte value. An id of zero represents an absent address.
#[derive(Default)]
pub(super) struct Encoder {
    pub bytes: Vec<u8>,
    ids: Vec<u8>,
    columns: [Vec<u8>; 8],
    time: u64,
    previous: u64,
    addresses: BTreeMap<Address, u64>,
}
impl Encoder {
    pub fn finish(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.bytes.len() + self.ids.len() + 2);
        put(&mut out, (self.ids.len() / 32) as u64);
        out.extend(self.ids);
        for col in self.columns {
            put(&mut out, col.len() as u64);
            out.extend(col);
        }
        out.extend(self.bytes);
        out
    }
    pub fn row<K: Key>(&mut self, r: &Row, keys: &[K], tail: bool) {
        let b = &mut self.bytes;
        put(&mut self.columns[0], r.height - self.previous);
        self.previous = r.height;
        for (col, n) in self.columns[1..].iter_mut().zip([
            r.timestamp ^ self.time,
            r.tx as u64,
            r.event as u64,
            r.kind as u64,
            r.amount,
            keys.len() as u64,
        ]) {
            put(col, n);
        }
        self.ids.extend(r.id);
        self.time = r.timestamp;
        for a in [r.from, r.to] {
            if let Some(a) = a {
                let next = self.addresses.len() as u64 + 1;
                let id = *self.addresses.entry(a).or_insert(next);
                put(&mut self.columns[7], id);
                if id == next {
                    b.extend(a.as_bytes())
                }
            } else {
                put(&mut self.columns[7], 0)
            }
        }
        if tail || r.kind == Kind::Move {
            for k in keys {
                put(b, k.code())
            }
        }
    }
}

pub(super) struct Event<K> {
    pub row: Row,
    pub count: usize,
    pub keys: Vec<K>,
}
pub(super) fn decode<K: Key>(bytes: &[u8], tail: bool) -> Result<Vec<Event<K>>> {
    let mut b = Input(bytes);
    let n = b.count(512)?;
    let mut ids = Input(b.take(32 * n)?);
    let mut cols: [Input; 8] = std::array::from_fn(|_| Input(&[]));
    for col in &mut cols {
        let len = b.count(bytes.len())?;
        *col = Input(b.take(len)?);
    }
    let mut rows = Vec::with_capacity(n);
    let mut time = 0;
    let mut addresses = Vec::new();
    let mut height = 0u64;
    for _ in 0..n {
        height = height.checked_add(cols[0].num()?).ok_or_else(bad)?;
        let timestamp = cols[1].num()? ^ time;
        time = timestamp;
        let tx = cols[2].count(u32::MAX as usize)? as u32;
        let event = cols[3].count(u32::MAX as usize)? as u32;
        let kind = KINDS[cols[4].count(KINDS.len() - 1)?];
        let amount = cols[5].num()?;
        let count = cols[6].count(60000)?;
        if count == 0 || (kind == Kind::Move && count != 2) || (!K::DIAMOND && count != 1) {
            return Err(bad());
        }
        let id = ids.fixed()?;
        let mut pair = [None, None];
        for a in &mut pair {
            let i = cols[7].count(addresses.len() + 1)?;
            if i != 0 {
                if i > addresses.len() {
                    addresses.push(Address::from(b.fixed()?))
                }
                *a = Some(addresses[i - 1]);
            }
        }
        let keys = if tail || kind == Kind::Move {
            (0..count)
                .map(|_| K::key(b.num()?))
                .collect::<Result<_>>()?
        } else {
            Vec::new()
        };
        rows.push(Event {
            row: Row {
                height,
                timestamp,
                tx,
                event,
                id,
                kind,
                from: pair[0],
                to: pair[1],
                amount,
            },
            count,
            keys,
        });
    }
    for c in cols {
        c.done()?
    }
    b.done()?;
    ids.done()?;
    Ok(rows)
}
