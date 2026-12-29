//! Immutable chronological segments. A query probes the sorted postings first,
//! then decodes only event pages containing a hit, newest first.
use super::{codec::*, *};
use std::{
    fs::File,
    io::{Read, Result, Seek, SeekFrom},
    sync::Mutex,
};

pub(super) const ROWS: usize = 384;
pub(super) const REFS: usize = 1024;
pub(super) const MAX_PAGES: usize = 6144;
#[derive(Clone, Copy, Default, Debug)]
pub(super) struct Page {
    pub first: u64,
    pub last: u64,
    pub offset: u32,
    pub packed: u32,
    pub raw: u32,
    pub crc: u32,
    pub count: u32,
    pub charge: u32,
}
pub(super) struct Segment {
    pub id: u64,
    pub size: usize,
    pub events: Box<[Page]>,
    pub posts: Box<[Page]>,
}
impl Segment {
    pub fn end(&self) -> u64 {
        self.events.last().unwrap().last
    }
    pub fn pages(&self) -> usize {
        self.events.len() + self.posts.len()
    }
}

type CachedPage = (u64, Box<[u8]>);
#[derive(Default)]
pub(super) struct Cache {
    // Track payload plus a conservative charge for tree nodes and LRU links.
    map: BTreeMap<(u64, u32), CachedPage>,
    clock: u64,
    pub used: usize,
}
pub(super) struct Reader {
    pub dir: std::path::PathBuf,
    pub max: usize,
    pub cache: Mutex<Cache>,
}
impl Reader {
    pub fn path(&self, id: u64) -> std::path::PathBuf {
        self.dir.join(format!("{id:016x}.seg"))
    }
    pub fn read<T>(&self, id: u64, p: &Page, visit: impl FnOnce(&[u8]) -> Result<T>) -> Result<T> {
        let key = (id, p.offset);
        let mut c = self.cache.lock().map_err(|_| bad())?;
        c.clock = c.clock.wrapping_add(1);
        let tick = c.clock;
        if let Some((seen, data)) = c.map.get_mut(&key) {
            *seen = tick;
            return visit(data);
        }
        if p.packed as usize > PAGE + 1024 {
            return Err(bad());
        }
        let mut f = File::open(self.path(id))?;
        f.seek(SeekFrom::Start(p.offset as u64))?;
        let mut bytes = vec![0; p.packed as usize];
        f.read_exact(&mut bytes)?;
        if crc32fast::hash(&bytes) != p.crc {
            return Err(bad());
        }
        let data = unpack(&bytes, p.raw as usize)?;
        let answer = visit(&data)?;
        let cost = data.len() + 192;
        if cost <= self.max {
            while cost > self.max - c.used {
                let k = *c.map.iter().min_by_key(|(_, v)| v.0).unwrap().0;
                c.used -= c.map.remove(&k).unwrap().1.len() + 192;
            }
            c.used += cost;
            c.map.insert(key, (tick, data));
        }
        Ok(answer)
    }
}
fn append(data: &mut Vec<u8>, level: i32, bytes: &[u8], mut p: Page) -> Result<Page> {
    let z = pack(bytes, level)?;
    p.offset = data.len() as u32;
    p.raw = bytes.len() as u32;
    p.packed = z.len() as u32;
    p.crc = crc32fast::hash(&z);
    data.extend(z);
    Ok(p)
}
impl<K: Key> History<K> {
    pub(super) fn encode(&mut self, id: u64, level: i32) -> Result<(Segment, Vec<u8>)> {
        let mut data = Vec::new();
        let mut events = Vec::new();
        let mut posts = Vec::new();
        let mut refs = Vec::with_capacity(self.rows.iter().map(|(_, k)| k.len()).sum());
        for (group, chunk) in self.rows.make_contiguous().chunks(ROWS).enumerate() {
            let mut e = Encoder::default();
            let mut charge = 0;
            for (j, (row, keys)) in chunk.iter().enumerate() {
                e.row(row, keys, false);
                charge += Self::charge(keys.len());
                let pos = u16::try_from(group * ROWS + j).map_err(|_| bad())?;
                for key in keys.iter() {
                    refs.push((key.code(), pos));
                }
            }
            events.push(append(
                &mut data,
                level,
                &e.finish(),
                Page {
                    first: chunk[0].0.height,
                    last: chunk.last().unwrap().0.height,
                    count: chunk.len() as u32,
                    charge: charge as u32,
                    ..Page::default()
                },
            )?);
        }
        refs.sort_unstable();
        for chunk in refs.chunks(REFS) {
            // Keep the uniformly distributed low bytes apart from the
            // compressible high gaps. Batch members share identical lists.
            let (mut low, mut high, mut ids, mut lists) =
                (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            let mut prev = 0;
            let mut seen = BTreeMap::<Vec<u16>, usize>::new();
            for list in chunk.chunk_by(|a, b| a.0 == b.0) {
                let key = list[0].0;
                low.push(key as u8);
                put(&mut high, (key >> 8) - prev);
                prev = key >> 8;
                let seq: Vec<_> = list.iter().map(|v| v.1).collect();
                let next = seen.len();
                let id = *seen.entry(seq).or_insert(next);
                put(&mut ids, if id == next { 0 } else { id as u64 + 1 });
                if id == next {
                    put(&mut lists, list.len() as u64);
                    let mut last = 0;
                    for &(_, i) in list {
                        put(&mut lists, (i - last) as u64);
                        last = i;
                    }
                }
            }
            let mut b = Vec::new();
            for col in [low, high, ids] {
                put(&mut b, col.len() as u64);
                b.extend(col)
            }
            b.extend(lists);
            posts.push(append(
                &mut data,
                level,
                &b,
                Page {
                    first: chunk[0].0,
                    last: chunk.last().unwrap().0,
                    count: chunk.len() as u32,
                    ..Page::default()
                },
            )?);
        }
        Ok((
            Segment {
                id,
                size: data.len(),
                events: events.into(),
                posts: posts.into(),
            },
            data,
        ))
    }

    pub(super) fn visit(
        &self,
        reader: Option<&Reader>,
        key: K,
        cut: u64,
        mut f: impl FnMut(&Row, &[K]),
    ) -> Result<()> {
        if !self.paged {
            for &i in self.posts.get(&key).into_iter().flatten().rev() {
                let (r, k) = &self.rows[i.wrapping_sub(self.base) as usize];
                if r.height > cut {
                    f(r, k)
                }
            }
            return Ok(());
        }
        for (r, k) in self.rows.iter().rev() {
            if r.height > cut && k.contains(&key) {
                f(r, k)
            }
        }
        let reader = reader.ok_or_else(bad)?;
        let code = key.code();
        for s in self.segments.iter().rev().take_while(|s| s.end() > cut) {
            let end = s.posts.partition_point(|p| p.first <= code);
            let mut loaded = None;
            let mut events = Vec::new();
            for p in s.posts[..end].iter().rev().take_while(|p| p.last >= code) {
                let hits = reader.read(s.id, p, |raw| find(raw, code))?;
                for pos in hits.into_iter().rev() {
                    let page = pos / ROWS;
                    if loaded != Some(page) {
                        let info = s.events.get(page).ok_or_else(bad)?;
                        events = reader.read(s.id, info, |bytes| decode::<K>(bytes, false))?;
                        loaded = Some(page);
                    }
                    let hit = events.get(pos % ROWS).ok_or_else(bad)?;
                    if hit.row.height > cut {
                        f(&hit.row, &hit.keys)
                    }
                }
            }
        }
        Ok(())
    }
    // Whole pages can be counted or skipped directly. Only the boundary
    // page(s) at a height cutoff require decoding.
    pub(super) fn stats(&self, reader: Option<&Reader>, cut: u64) -> Result<Stats> {
        let mut out = Stats::default();
        for s in &self.segments {
            if s.end() <= cut {
                continue;
            }
            for p in &s.events {
                if p.last <= cut {
                    continue;
                }
                if p.first > cut {
                    out.add(p.first, p.count as usize, p.charge as usize);
                } else {
                    let rows = reader
                        .ok_or_else(bad)?
                        .read(s.id, p, |b| decode::<K>(b, false))?;
                    for hit in rows {
                        if hit.row.height > cut {
                            out.add(hit.row.height, 1, Self::charge(hit.count))
                        }
                    }
                }
            }
        }
        if let Some((r, _)) = self.rows.front() {
            if r.height > cut {
                out.add(r.height, self.rows.len(), self.bytes)
            } else {
                for (r, k) in &self.rows {
                    if r.height > cut {
                        out.add(r.height, 1, Self::charge(k.len()))
                    }
                }
            }
        }
        Ok(out)
    }
}
#[derive(Default)]
pub(super) struct Stats {
    pub count: usize,
    pub bytes: usize,
    pub oldest: Option<u64>,
}
impl Stats {
    fn add(&mut self, h: u64, count: usize, bytes: usize) {
        self.oldest.get_or_insert(h);
        self.count += count;
        self.bytes += bytes;
    }
}
pub(super) fn find(bytes: &[u8], want: u64) -> Result<Vec<usize>> {
    let mut b = Input(bytes);
    let n = b.count(REFS)?;
    let low = b.take(n)?;
    let len = b.count(PAGE)?;
    let mut high = Input(b.take(len)?);
    let len = b.count(PAGE)?;
    let mut ids = Input(b.take(len)?);
    let mut prefix = 0u64;
    for (i, &suffix) in low.iter().enumerate() {
        prefix = prefix.checked_add(high.num()?).ok_or_else(bad)?;
        let code = (prefix << 8) | suffix as u64;
        if code > want {
            break;
        }
        if code == want {
            let mut next = 0;
            for _ in 0..i {
                if ids.num()? == 0 {
                    next += 1
                }
            }
            let target = ids.count(REFS)?.checked_sub(1).unwrap_or(next);
            for _ in 0..target {
                for _ in 0..b.count(REFS)? {
                    b.num()?;
                }
            }
            let mut hits = Vec::new();
            let mut pos = 0;
            for _ in 0..b.count(REFS)? {
                pos += b.count(u16::MAX as usize)?;
                hits.push(pos);
            }
            return Ok(hits);
        }
    }
    Ok(Vec::new())
}
