//! One atomic checkpoint owns a set of immutable, numbered segments. The
//! checkpoint includes the bounded, unsealed tail and pending balance work.
//! No per-block journal or accumulating backup generations.
use super::{codec::*, pages::*, *};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
    sync::Mutex,
};
type Result<T> = io::Result<T>;
const MAGIC: &[u8; 8] = b"HACOBJ04";
const CURRENT: &str = "current";
const TEMP: &str = "current.new";
const MAX_META: usize = 2 << 20;
const MAX_SEGMENTS: usize = 512;
fn alloc(n: usize) -> usize {
    n.div_ceil(4096) * 4096
}
fn error(e: io::Error) -> sys::Error {
    errf!("object cache: {e}")
}

#[derive(Clone, Copy, Debug)]
pub struct CacheConfig {
    pub enable: bool,
    pub max_disk_bytes: usize,
    pub max_cache_bytes: usize,
    pub max_pending_bytes: usize,
    pub checkpoint_interval: u64,
    pub compression_level: i32,
}
impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enable: true,
            max_disk_bytes: 16 << 20,
            max_cache_bytes: 2 << 20,
            max_pending_bytes: 512 << 10,
            checkpoint_interval: 16384,
            compression_level: 9,
        }
    }
}
impl CacheConfig {
    pub fn validate(mut self) -> Ret<Self> {
        // No user cap still respects the cache format and staging limits.
        if self.max_disk_bytes == 0 {
            self.max_disk_bytes = 1 << 30;
        }
        if self.max_cache_bytes == 0 {
            self.max_cache_bytes = 64 << 20;
        }
        if self.max_pending_bytes == 0 {
            self.max_pending_bytes = 524288.min(self.max_disk_bytes / 4);
        }
        if !(1 << 20..=1 << 30).contains(&self.max_disk_bytes)
            || self.max_cache_bytes > 64 << 20
            || !(16384..=524288).contains(&self.max_pending_bytes)
            || self.max_pending_bytes > self.max_disk_bytes / 4
            || !(1..=9).contains(&self.compression_level)
            || self.checkpoint_interval == 0
        {
            return Err(errf!("invalid [hascan.object_cache] limits"));
        }
        Ok(self)
    }
}
pub(super) struct Disk {
    pub reader: Arc<Reader>,
    pub cfg: CacheConfig,
    pub ready: bool,
    pub saved: u64,
    last_save: std::time::Instant,
    genesis: [u8; 32],
    next: u64,
    files: BTreeMap<u64, usize>,
    current: usize,
    lock: Option<File>,
    #[cfg(test)]
    pub peak: usize,
}
impl ObjectHistory {
    pub fn persistent(c: ObjectConfig, dir: &Path, cfg: CacheConfig) -> Ret<Self> {
        let cfg = cfg.validate()?;
        let service = Self::new(c);
        if cfg.enable && (c.diamond.enabled || c.asset.enabled) {
            let mut x = service.0.write().unwrap();
            x.diamonds.paged = true;
            x.assets.paged = true;
            x.disk = Some(Disk {
                reader: Arc::new(Reader {
                    dir: dir.join("objects-v3"),
                    max: cfg.max_cache_bytes,
                    cache: Mutex::default(),
                }),
                cfg,
                ready: false,
                saved: 0,
                last_save: std::time::Instant::now(),
                genesis: [0; 32],
                next: 1,
                files: BTreeMap::new(),
                current: 0,
                lock: None,
                #[cfg(test)]
                peak: 0,
            });
            // Bound both B-trees (including dirty entries) and their checkpoint
            // representation independently of a legacy, very large max_pairs.
            x.max_pairs = x.config.max_pairs.min(4096).min(cfg.max_disk_bytes / 1024);
        }
        Ok(service)
    }
}
impl Disk {
    fn open(&mut self) -> Result<()> {
        let dir = &self.reader.dir;
        fs::create_dir_all(dir)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("lock"))?;
        lock.try_lock().map_err(io::Error::from)?;
        self.lock = Some(lock);
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name == TEMP {
                fs::remove_file(entry.path())?
            } else if name == CURRENT {
                self.current = alloc(entry.metadata()?.len() as usize);
            } else if let Some(id) = name
                .strip_suffix(".seg")
                .filter(|s| s.len() == 16)
                .and_then(|s| u64::from_str_radix(s, 16).ok())
            {
                if self.files.len() > 2 * MAX_SEGMENTS {
                    return Err(bad());
                }
                self.next = self.next.max(id.checked_add(1).ok_or_else(bad)?);
                self.files
                    .insert(id, alloc(entry.metadata()?.len() as usize));
            }
        }
        Ok(())
    }
    fn sync(&self) -> Result<()> {
        #[cfg(unix)]
        File::open(&self.reader.dir)?.sync_all()?;
        Ok(())
    }
    fn used(&self) -> usize {
        self.current + self.files.values().sum::<usize>()
    }
    fn fits(&self, n: usize) -> bool {
        self.used().saturating_add(alloc(n)) <= self.cfg.max_disk_bytes
    }
    fn write(&mut self, path: &Path, bytes: &[u8]) -> Result<()> {
        if !self.fits(bytes.len()) {
            return Err(io::Error::other("object disk budget exceeded"));
        }
        #[cfg(test)]
        {
            self.peak = self.peak.max(self.used() + alloc(bytes.len()));
        }
        let mut file = File::options().create_new(true).write(true).open(path)?;
        file.write_all(bytes)?;
        file.sync_all()
    }
    fn sweep(&mut self, live: &BTreeSet<u64>) -> Result<()> {
        let dead: Vec<_> = self
            .files
            .keys()
            .filter(|k| !live.contains(k))
            .copied()
            .collect();
        for id in dead {
            fs::remove_file(self.reader.path(id))?;
            self.files.remove(&id);
        }
        Ok(())
    }
    fn forget(&mut self) -> Result<()> {
        match fs::remove_file(self.reader.dir.join(CURRENT)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        self.current = 0;
        self.sync()
    }
}

fn policy(c: ObjectConfig) -> Vec<u8> {
    let mut b = vec![];
    for l in [c.diamond, c.asset] {
        for n in [
            l.enabled as u64,
            l.keep_blocks,
            l.prune_through,
            l.max_events as u64,
            l.max_bytes as u64,
        ] {
            put(&mut b, n)
        }
    }
    put(&mut b, c.max_pairs as u64);
    b
}
impl<K: Key> History<K> {
    fn finish_segment(&mut self, s: Segment) {
        self.rows = VecDeque::new();
        self.bytes = 0;
        self.attach(s);
    }
    fn save(&self, b: &mut Vec<u8>, height: u64) {
        for n in [
            self.pruned.min(height),
            self.gap,
            self.segments.len() as u64,
        ] {
            put(b, n)
        }
        for s in &self.segments {
            put(b, s.id);
            put(b, s.size as u64);
            for pages in [&s.events, &s.posts] {
                put(b, pages.len() as u64);
                for p in pages.iter() {
                    for n in [
                        p.first,
                        p.last,
                        p.packed as u64,
                        p.raw as u64,
                        p.crc as u64,
                        p.count as u64,
                        p.charge as u64,
                    ] {
                        put(b, n)
                    }
                }
            }
        }
        put(b, self.rows.len() as u64);
        let mut e = Encoder::default();
        for (i, (r, keys)) in self.rows.iter().enumerate() {
            e.row(r, keys, true);
            if (i + 1) % ROWS == 0 || i + 1 == self.rows.len() {
                let data = e.finish();
                put(b, data.len() as u64);
                b.extend(data);
                e = Encoder::default();
            }
        }
    }
    fn attach(&mut self, s: Segment) {
        for p in &s.events {
            self.sealed_count += p.count as usize;
            self.sealed_bytes += p.charge as usize;
        }
        self.segments.push_back(s);
    }
    fn load(
        &mut self,
        b: &mut Input<'_>,
        d: &Disk,
        height: u64,
        remaining: &mut usize,
    ) -> Result<()> {
        self.paged = true;
        self.pruned = b.num()?;
        self.gap = b.num()?;
        if self.gap > height || self.pruned > height {
            return Err(bad());
        }
        let mut last = 0;
        for _ in 0..b.count(MAX_SEGMENTS)? {
            let id = b.num()?;
            let size = b.count(MAX_META)?;
            if d.files.get(&id) != Some(&alloc(size)) {
                return Err(bad());
            }
            let mut offset = 0;
            let mut read_pages = |events: bool| -> Result<Box<[Page]>> {
                let n = b.count(*remaining)?;
                if n == 0 {
                    return Err(bad());
                }
                *remaining -= n;
                let mut pages = Vec::with_capacity(n);
                for _ in 0..n {
                    let p = Page {
                        first: b.num()?,
                        last: b.num()?,
                        offset,
                        packed: b.count(PAGE + 1024)? as u32,
                        raw: b.count(PAGE)? as u32,
                        crc: b.count(u32::MAX as usize)? as u32,
                        count: b.count(if events { ROWS } else { REFS })? as u32,
                        charge: b.count(MAX_META)? as u32,
                    };
                    if p.first > p.last || p.count == 0 {
                        return Err(bad());
                    }
                    if events {
                        if p.first < last || p.last > height {
                            return Err(bad());
                        }
                        last = p.last;
                    }
                    offset += p.packed;
                    pages.push(p);
                }
                Ok(pages.into())
            };
            let s = Segment {
                id,
                size,
                events: read_pages(true)?,
                posts: read_pages(false)?,
            };
            if offset as usize != size {
                return Err(bad());
            }
            // Stream through packed bytes once. No old receipts, no expanded
            // histories, and a corrupt segment never yields complete coverage.
            let mut f = File::open(d.reader.path(id))?;
            if f.metadata()?.len() != size as u64 {
                return Err(bad());
            }
            let mut buf = [0u8; PAGE + 1024];
            for p in s.events.iter().chain(s.posts.iter()) {
                let data = &mut buf[..p.packed as usize];
                f.read_exact(data)?;
                if crc32fast::hash(data) != p.crc {
                    return Err(bad());
                }
            }
            self.attach(s);
        }
        let mut left = b.count(d.cfg.max_pending_bytes / 100)?;
        while left > 0 {
            let n = b.count(MAX_META)?;
            let rows = decode::<K>(b.take(n)?, true)?;
            if rows.is_empty() || rows.len() > left {
                return Err(bad());
            }
            left -= rows.len();
            for e in rows {
                if e.row.height < last || e.row.height > height || e.row.height <= self.pruned {
                    return Err(bad());
                }
                last = e.row.height;
                self.push(e.row, e.keys.into());
                if self.bytes > d.cfg.max_pending_bytes {
                    return Err(bad());
                }
            }
        }
        Ok(())
    }
    fn enforce(&mut self, reader: &Reader) -> Result<()> {
        if self.bytes + self.sealed_bytes <= self.limits.max_bytes
            && self.rows.len() + self.sealed_count <= self.limits.max_events
        {
            return Ok(());
        }
        let mut stats = self.stats(Some(reader), self.pruned)?;
        if stats.bytes <= self.limits.max_bytes && stats.count <= self.limits.max_events {
            return Ok(());
        }
        // Drop whole heights, including any that straddle a page.
        let mut cut = self.pruned;
        'outer: for s in &self.segments {
            for p in &s.events {
                if p.last <= self.pruned {
                    continue;
                }
                if p.first > self.pruned
                    && (stats.count.saturating_sub(p.count as usize) >= self.limits.max_events
                        || stats.bytes.saturating_sub(p.charge as usize) >= self.limits.max_bytes)
                {
                    stats.count -= p.count as usize;
                    stats.bytes -= p.charge as usize;
                    cut = p.last;
                    if stats.bytes <= self.limits.max_bytes && stats.count <= self.limits.max_events
                    {
                        break 'outer;
                    }
                } else {
                    for e in reader.read(s.id, p, |v| decode::<K>(v, false))? {
                        if e.row.height <= self.pruned {
                            continue;
                        }
                        stats.count -= 1;
                        stats.bytes -= Self::charge(e.count);
                        cut = e.row.height;
                        if stats.bytes <= self.limits.max_bytes
                            && stats.count <= self.limits.max_events
                        {
                            break 'outer;
                        }
                    }
                }
            }
        }
        for (r, k) in &self.rows {
            if stats.bytes <= self.limits.max_bytes && stats.count <= self.limits.max_events {
                break;
            }
            cut = r.height;
            stats.count -= 1;
            stats.bytes -= Self::charge(k.len());
        }
        self.prune(cut);
        Ok(())
    }
}

impl Index {
    fn segments(&self) -> impl Iterator<Item = &Segment> {
        self.diamonds.segments.iter().chain(&self.assets.segments)
    }
    fn live(&self) -> BTreeSet<u64> {
        self.segments().map(|s| s.id).collect()
    }
    fn snapshot(&self, d: &Disk) -> Result<Vec<u8>> {
        let mut b = policy(self.config);
        put(&mut b, d.cfg.max_pending_bytes as u64);
        put(&mut b, d.cfg.max_disk_bytes as u64);
        put(&mut b, self.max_pairs as u64);
        b.extend(d.genesis);
        b.extend(self.revision);
        put(&mut b, self.height);
        b.extend(self.hash);
        put(&mut b, self.tip_time.unwrap_or(0));
        put(&mut b, self.verified_at.map_or(0, |h| h + 1));
        put(&mut b, self.omitted as u64);
        put(&mut b, self.holdings.len() as u64);
        for (&s, m) in &self.holdings {
            put(&mut b, s);
            put(&mut b, m.issuer.is_some() as u64);
            if let Some(a) = m.issuer {
                b.extend(a.as_bytes())
            }
            put(&mut b, m.limited as u64);
            put(&mut b, m.supply);
            put(&mut b, m.balances.len() as u64);
            for (a, n) in &m.balances {
                b.extend(a.as_bytes());
                put(&mut b, *n);
                put(&mut b, self.dirty.contains(&(s, *a)) as u64);
            }
        }
        self.diamonds.save(&mut b, self.height);
        self.assets.save(&mut b, self.height);
        if b.len() > MAX_META {
            return Err(bad());
        }
        let mut out = MAGIC.to_vec();
        for chunk in b.chunks(PAGE) {
            let z = pack(chunk, 3)?;
            put(&mut out, chunk.len() as u64);
            put(&mut out, z.len() as u64);
            out.extend(z);
        }
        out.extend(crc32fast::hash(&out).to_le_bytes());
        Ok(out)
    }

    fn read_snapshot(&mut self, d: &Disk) -> Result<bool> {
        if d.current > MAX_META + PAGE {
            return Err(bad());
        }
        let data = fs::read(d.reader.dir.join(CURRENT))?;
        let (data, check) = data
            .split_at_checked(data.len().saturating_sub(4))
            .ok_or_else(bad)?;
        if check != crc32fast::hash(data).to_le_bytes() {
            return Err(bad());
        }
        let mut raw = Input(data.strip_prefix(MAGIC).ok_or_else(bad)?);
        let mut bytes = Vec::new();
        while !raw.0.is_empty() {
            let len = raw.count(PAGE)?;
            let n = raw.count(PAGE + 1024)?;
            if bytes.len() + len > MAX_META || len == 0 {
                return Err(bad());
            }
            bytes.extend_from_slice(&unpack(raw.take(n)?, len)?);
        }
        // A stricter policy can be applied directly to the restored
        // prefix. A looser policy needs the original receipts to backfill.
        let changed = !bytes.starts_with(&policy(self.config));
        let mut b = Input(&bytes);
        for l in [self.config.diamond, self.config.asset] {
            let enabled = b.num()?;
            let keep = b.num()?;
            let through = b.num()?;
            let events = b.num()?;
            let size = b.num()?;
            if enabled != l.enabled as u64
                || (keep != 0 && (l.keep_blocks == 0 || l.keep_blocks > keep))
                || l.prune_through < through
                || l.max_events as u64 > events
                || l.max_bytes as u64 > size
            {
                return Err(bad());
            }
        }
        if b.num()? != self.config.max_pairs as u64 {
            return Err(bad());
        }
        if b.num()? != d.cfg.max_pending_bytes as u64 || b.num()? != d.cfg.max_disk_bytes as u64 {
            return Err(bad());
        }
        if b.num()? != self.max_pairs as u64 || b.fixed::<32>()? != d.genesis {
            return Err(bad());
        }
        if b.fixed::<16>()? != self.revision {
            return Err(bad());
        }
        self.height = b.num()?;
        self.hash = b.fixed()?;
        let t = b.num()?;
        self.tip_time = (t != 0).then_some(t);
        self.verified_at = b.num()?.checked_sub(1);
        self.omitted = b.count(1)? != 0;
        for _ in 0..b.count(self.max_pairs)? {
            let s = b.num()?;
            let issuer = if b.count(1)? == 1 {
                Some(Address::from(b.fixed()?))
            } else {
                None
            };
            let limited = b.count(1)? != 0;
            let supply = b.num()?;
            let mut balances = BTreeMap::new();
            for _ in 0..b.count(self.max_pairs - self.pairs)? {
                let a = Address::from(b.fixed()?);
                balances.insert(a, b.num()?);
                self.pairs += 1;
                if b.count(1)? == 1 {
                    self.dirty.insert((s, a));
                }
            }
            self.holdings.insert(
                s,
                Holdings {
                    limited,
                    issuer,
                    supply,
                    balances,
                },
            );
        }
        let mut remaining = MAX_PAGES;
        self.diamonds.load(&mut b, d, self.height, &mut remaining)?;
        self.assets.load(&mut b, d, self.height, &mut remaining)?;
        if self.diamonds.bytes + self.assets.bytes > d.cfg.max_pending_bytes {
            return Err(bad());
        }
        b.done()?;
        Ok(changed)
    }
    pub(super) fn bind_revision(&mut self, revision: [u8; 16]) -> Ret<()> {
        if self.revision == revision {
            return Ok(());
        }
        if self.height != 0 {
            // Keep the lock, file sequence and process-local pruning policy.
            // Retire the old manifest before reusing any of its disk budget.
            let mut fresh = Index::empty(self.config);
            fresh.max_pairs = self.max_pairs;
            fresh.diamonds.temporary = self.diamonds.temporary;
            fresh.assets.temporary = self.assets.temporary;
            if let Some(d) = &mut self.disk {
                d.forget().map_err(error)?;
                d.sweep(&BTreeSet::new()).map_err(error)?;
                d.saved = 0;
                fresh.diamonds.paged = true;
                fresh.assets.paged = true;
            }
            fresh.disk = self.disk.take();
            *self = fresh;
        }
        self.revision = revision;
        Ok(())
    }
    pub(super) fn restore(
        &mut self,
        genesis: [u8; 32],
        tip: u64,
        hash: impl FnOnce(u64) -> Ret<[u8; 32]>,
    ) -> Ret<()> {
        let d = self.disk.as_mut().unwrap();
        d.open().map_err(error)?;
        d.genesis = genesis;
        if d.current != 0 {
            let start = std::time::Instant::now();
            let mut fresh = Index::empty(self.config);
            fresh.max_pairs = self.max_pairs;
            fresh.revision = self.revision;
            let read = if d.used() <= d.cfg.max_disk_bytes {
                fresh.read_snapshot(d)
            } else {
                Err(bad())
            };
            if let Err(e) = &read
                && !matches!(
                    e.kind(),
                    io::ErrorKind::InvalidData
                        | io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::NotFound
                )
            {
                return Err(errf!("read object cache: {e}"));
            }
            if let Ok(changed) = read
                && fresh.height <= tip
                && hash(fresh.height)? == fresh.hash
            {
                if changed {
                    fresh.diamonds.advance(fresh.height, true);
                    fresh.assets.advance(fresh.height, true);
                    fresh.diamonds.enforce(&d.reader).map_err(error)?;
                    fresh.assets.enforce(&d.reader).map_err(error)?;
                } else {
                    d.saved = fresh.height;
                }
                fresh.disk = self.disk.take();
                *self = fresh;
                sys::notice!(
                    "[hascan] restored object checkpoint height={} in {:?}",
                    self.height,
                    start.elapsed()
                );
            } else {
                sys::notice!(
                    "[hascan] incompatible or damaged object checkpoint, rebuilding stable history"
                );
                d.forget().map_err(error)?;
            }
        }
        // Publish the new directory before unlinking anything referenced by
        // the previous policy. Otherwise an interrupted restart loses both.
        if self.height != 0 && self.disk.as_ref().unwrap().saved == 0 {
            self.commit()?;
        }
        let live = self.live();
        let d = self.disk.as_mut().unwrap();
        d.sweep(&live).map_err(error)?;
        d.ready = true;
        Ok(())
    }
    fn evict(&mut self) -> bool {
        match (self.diamonds.segments.front(), self.assets.segments.front()) {
            (Some(d), a) if a.is_none_or(|s| d.end() <= s.end()) => self.diamonds.prune(d.end()),
            (_, Some(a)) => self.assets.prune(a.end()),
            _ => return false,
        }
        true
    }
    fn publish(&mut self) -> Result<()> {
        let bytes = self.snapshot(self.disk.as_ref().unwrap())?;
        let live = self.live();
        let d = self.disk.as_mut().unwrap();
        let temp = d.reader.dir.join(TEMP);
        d.write(&temp, &bytes)?;
        d.sync()?;
        fs::rename(temp, d.reader.dir.join(CURRENT))?;
        d.sync()?;
        d.current = alloc(bytes.len());
        d.saved = self.height;
        d.last_save = std::time::Instant::now();
        d.sweep(&live)
    }
    pub(super) fn commit(&mut self) -> Ret<()> {
        if self.disk.is_some() && self.height != 0 {
            self.publish().map_err(error)?
        }
        Ok(())
    }

    pub(super) fn seal(&mut self, diamond: bool) -> Result<()> {
        let d = self.disk.as_ref().unwrap();
        let id = d.next;
        let level = d.cfg.compression_level;
        let (s, data) = if diamond {
            self.diamonds.encode(id, level)?
        } else {
            self.assets.encode(id, level)?
        };
        #[cfg(test)]
        if diamond {
            super::bench::audit(&self.diamonds, &s, &data)
        } else {
            super::bench::audit(&self.assets, &s, &data)
        }
        let cfg = d.cfg;
        let mut retired = false;
        // Charge both manifests, even during atomic replacement. The tail
        // encoding is smaller than its row charge. Allow 80 bytes per holder
        // including its asset header, 40 per page, 24 per segment, plus frame
        // overhead. Prevent obsolete files from accumulating on long scans.
        let reserve = loop {
            let pages = self.segments().map(Segment::pages).sum::<usize>() + s.pages();
            let count = self.segments().count() + 1;
            let bytes = self.segments().map(|s| alloc(s.size)).sum::<usize>() + alloc(data.len());
            let reserve = alloc(
                cfg.max_pending_bytes + 80 * self.max_pairs + 40 * pages + 24 * count + 16384,
            );
            if pages <= MAX_PAGES
                && count <= MAX_SEGMENTS
                && bytes + 2 * reserve <= cfg.max_disk_bytes
            {
                break reserve;
            }
            if !self.evict() {
                return Err(bad());
            }
            retired = true;
        };
        let d = self.disk.as_ref().unwrap();
        if retired || d.files.len() >= MAX_SEGMENTS || !d.fits(data.len() + reserve) {
            self.publish()?;
        }
        let d = self.disk.as_mut().unwrap();
        d.write(&d.reader.path(id), &data)?;
        d.files.insert(id, alloc(data.len()));
        d.next += 1;
        if diamond {
            self.diamonds.finish_segment(s)
        } else {
            self.assets.finish_segment(s)
        }
        Ok(())
    }
    pub(super) fn catchup_due(&self) -> bool {
        self.disk.as_ref().is_some_and(|d| {
            self.height.saturating_sub(d.saved) >= 4096
                || (self.height > d.saved && d.last_save.elapsed().as_secs() >= 30)
        })
    }

    pub(super) fn maintain(&mut self) -> Ret<()> {
        let Some(d) = self.disk.as_ref() else {
            return Ok(());
        };
        let budget = d.cfg.max_pending_bytes;
        let due = self.height.saturating_sub(d.saved) >= d.cfg.checkpoint_interval;
        self.diamonds.enforce(&d.reader).map_err(error)?;
        self.assets.enforce(&d.reader).map_err(error)?;
        while self.diamonds.bytes + self.assets.bytes >= budget {
            self.seal(self.diamonds.bytes >= self.assets.bytes)
                .map_err(error)?;
        }
        if due {
            self.commit()?
        }
        Ok(())
    }
}
