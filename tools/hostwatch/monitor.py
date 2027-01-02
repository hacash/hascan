#!/usr/bin/env python3
"""A bounded Linux host recorder. Python 3.6+, no dependencies or root."""
import argparse
import errno
import fcntl
import http.client
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import time

MIB = 1024 * 1024
HZ = os.sysconf('SC_CLK_TCK')
PAGE_KB = os.sysconf('SC_PAGE_SIZE') // 1024
TARGET = re.compile('hascan|fullnode|hacash', re.I)


def read(path):
    try:
        with open(path, errors='replace') as f:
            return f.read()
    except OSError:
        return ''


def counters(path, keys):
    result = {}
    for line in read(path).splitlines():
        parts = line.split()
        if len(parts) >= 2 and parts[0].rstrip(':') in keys and parts[1].isdigit():
            result[parts[0].rstrip(':')] = int(parts[1])
    return result


def pressure():
    values = {}
    for resource in ('cpu', 'io', 'memory'):
        for line in read('/proc/pressure/' + resource).splitlines():
            kind, avg, *_ = line.split()
            values[resource + '_' + kind] = float(avg.split('=')[1])
    return values


def volumes():
    paths = {'/'}
    for line in read('/proc/self/mounts').splitlines():
        dev, path, fs, *_ = line.split()
        if dev.startswith('/dev/') and fs in ('ext2','ext3','ext4','xfs','btrfs','f2fs','zfs'):
            paths.add(path.replace(r'\040', ' '))
    out = {}
    for path in sorted(paths):
        try:
            s = os.statvfs(path)
            out[path] = dict(free_mb=s.f_bavail*s.f_frsize//MIB,
                             total_mb=s.f_blocks*s.f_frsize//MIB,
                             inodes_free=s.f_favail, inodes=s.f_files)
        except OSError as e:
            out[path] = dict(error=e.errno)
    return out


def devices():
    result = {}
    for line in read('/proc/diskstats').splitlines():
        fields = line.split()
        name = fields[2]
        if len(fields) >= 14 and not name.startswith(('loop','ram')) and os.path.exists('/sys/block/'+name):
            result[name] = list(map(int, fields[3:14]))
    return result


def io_stats(old, new, dt):
    result = {}
    for name, current in new.items():
        values = dict(inflight=current[8])
        if name in old:
            d = [a-b for a,b in zip(current,old[name])]
            values.update(read_mb_s=round(d[2]/2048/dt, 2), write_mb_s=round(d[6]/2048/dt, 2),
                          busy_pct=round(d[9]/10/dt, 1), avg_queue=round(d[10]/1000/dt, 2))
            if d[0]+d[4] > 0:
                values['await_ms'] = round((d[3]+d[7])/(d[0]+d[4]), 1)
        result[name] = values
    return result


def memory_group(pid_dir, root=Path('/sys/fs/cgroup')):
    """Read the process's v2 memory accounting, including filesystem cache."""
    for line in read(pid_dir / 'cgroup').splitlines():
        if not line.startswith('0::/'):
            continue
        relative = line[4:]
        if not relative or '..' in Path(relative).parts or relative.startswith('/'):
            return {}
        folder = root / relative
        stats = counters(folder / 'memory.stat', ('anon','file','file_dirty','kernel'))
        for field in ('current','peak','high','max','swap.current'):
            value = read(folder / ('memory.'+field)).strip()
            if value.isdigit():
                stats[field] = int(value)
            elif value == 'max':
                stats[field] = value
        if stats:
            stats['events'] = counters(folder / 'memory.events', ('high','max','oom','oom_kill'))
            stats['path'] = relative
        return stats
    return {}


def processes(old, dt):
    snapshot, rows = {}, []
    for pid in os.listdir('/proc'):
        if not pid.isdigit():
            continue
        base = '/proc/' + pid + '/'
        raw = read(base+'stat')
        name, _, fields = raw.rpartition(')')
        parts = fields.split()
        if len(parts) < 22:
            continue
        name = name.partition('(')[2]
        start = int(parts[19])
        key = (pid, start)
        ticks = int(parts[11])+int(parts[12])
        snapshot[key] = ticks
        rss = int(parts[21])*PAGE_KB//1024
        cpu = round(100*(ticks-old[key])/HZ/dt, 1) if key in old else None
        rows.append(dict(pid=int(pid), name=name, start_ticks=start, state=parts[0],
                         threads=int(parts[17]), rss_mb=rss, cpu_pct=cpu))
    chosen = [p for p in rows if TARGET.search(p['name'])]
    for metric in ('rss_mb', 'cpu_pct'):
        for row in sorted(rows, key=lambda p:p[metric] or 0, reverse=True)[:4]:
            if row not in chosen:
                chosen.append(row)
    blocked = [p for p in rows if p['state']=='D']
    for row in blocked[:4]:
        if row not in chosen:
            chosen.append(row)
    for row in chosen[:32]:
        base = '/proc/{}/'.format(row['pid'])
        row.update(counters(base+'status', ('VmSwap','RssAnon','RssFile','VmHWM')))
        row.update(counters(base+'io', ('read_bytes','write_bytes')))
        if TARGET.search(row['name']):
            group = memory_group(Path(base))
            if group:
                row['cgroup'] = group
            try:
                row['exe'] = os.readlink(base+'exe')
                row['fds'] = len(os.listdir(base+'fd'))
            except OSError:
                pass
        if row['state']=='D':
            row['wchan'] = read(base+'wchan').strip()
    return snapshot, chosen[:32], len(blocked)


def network():
    out = {'tcp': next((x for x in read('/proc/net/sockstat').splitlines() if x.startswith('TCP:')), '')}
    for key in ('nf_conntrack_count', 'nf_conntrack_max'):
        n = read('/proc/sys/net/netfilter/'+key).strip()
        if n.isdigit():
            out[key] = int(n)
    lines = read('/proc/net/netstat').splitlines()
    for k,v in zip(lines[::2],lines[1::2]):
        if k.startswith('TcpExt:'):
            for name,value in zip(k.split(),v.split()):
                if name in ('ListenOverflows','ListenDrops','TCPMemoryPressures'):
                    out[name] = int(value)
    return out


def heights(ports):
    """Only poll explicitly supplied loopback APIs. Read conflicts are gaps."""
    result = {}
    for port, path in zip(ports, ('/latest', '/v1/status')):
        conn = http.client.HTTPConnection('127.0.0.1', port, timeout=0.5)
        try:
            conn.request('GET', path)
            reply = conn.getresponse()
            if reply.status != 200:
                continue
            data = json.loads(reply.read(65536))
            if path == '/latest' and data.get('ret') == 0:
                result.update(node=data['height'], stable=data['stable_height'])
            elif data.get('ok'):
                result['scan'] = data['coverage']['indexed_through_height']
        except (OSError, http.client.HTTPException, ValueError, KeyError, TypeError, AttributeError):
            pass
        finally:
            conn.close()
    return result


def sample(prev):
    now = time.monotonic()
    dt = max(0.001,now-prev.get('time',now))
    stat = read('/proc/stat').splitlines()
    cpu = list(map(int,stat[0].split()[1:9]))
    record = dict(utc=time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime()),
                  boot=read('/proc/sys/kernel/random/boot_id').strip(),
                  uptime_s=int(float(read('/proc/uptime').split()[0])),
                  load=read('/proc/loadavg').split()[:4], cores=os.cpu_count(),
                  psi10=pressure(), net=network(), file_nr=read('/proc/sys/fs/file-nr').split())
    if prev:
        record['interval_s'] = round(dt,2)
        d = [a-b for a,b in zip(cpu,prev['cpu'])]
        for field,n in [('busy',sum(d[:3])+sum(d[5:7])),('iowait',d[4]),('steal',d[7])]:
            record[field+'_pct'] = round(n*100/max(1,sum(d)),1)
    record['mem_kb'] = counters('/proc/meminfo', ('MemTotal','MemAvailable','Cached','SwapTotal',
                                   'SwapFree','Dirty','Writeback','SUnreclaim','AnonPages'))
    record['vm'] = counters('/proc/vmstat', ('pswpin','pswpout','oom_kill','pgmajfault',
                              'pgscan_direct','pgscan_kswapd','allocstall_normal'))
    disks = devices()
    record['io'] = io_stats(prev.get('disks',{}),disks,dt)
    tasks, record['procs'], record['blocked'] = processes(prev.get('tasks',{}),dt)
    record['fs'] = volumes()
    prev.update(time=now,cpu=cpu,disks=disks,tasks=tasks)
    return record


def append(path, data, limit, backups):
    if path.exists() and path.stat().st_size+len(data)>limit:
        for i in range(backups,0,-1):
            src = Path(str(path)+'.'+str(i-1)) if i>1 else path
            if src.exists():
                src.replace(str(path)+'.'+str(i))
    with path.open('ab',buffering=0) as f:
        if f.write(data) != len(data):
            raise OSError(errno.ENOSPC,'partial sample')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--dir', type=Path, default=Path.home()/'.hascan-watch')
    parser.add_argument('--interval', type=int, default=10)
    parser.add_argument('--hours', type=float, default=48)
    parser.add_argument('--once', action='store_true')
    parser.add_argument('--ports', type=int, nargs=2, metavar=('NODE', 'SCAN'),
                        help='query the two local HTTP ports of the new hascan')
    args = parser.parse_args()
    if args.ports and any(not 1 <= p <= 65535 for p in args.ports):
        parser.error('ports must be between 1 and 65535')
    if args.once:
        record = sample({})
        if args.ports:
            record['heights'] = heights(args.ports)
        print(json.dumps(record,ensure_ascii=False))
        return
    if args.interval < 2 or not 0 < args.hours <= 168:
        parser.error('interval >= 2s, hours in (0,168]')
    os.umask(0o077)
    args.dir.mkdir(mode=0o700,parents=True,exist_ok=True)
    lock = (args.dir/'recorder.pid').open('a+')
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit('recorder already active')
    lock.seek(0)
    lock.truncate()
    print(os.getpid(), file=lock, flush=True)
    prev, emergency = {}, None
    end = time.monotonic()+args.hours*3600
    while time.monotonic() < end:
        t = time.monotonic()
        record = sample(prev)
        if args.ports:
            record['heights'] = heights(args.ports)
        data = (json.dumps(record,separators=(',',':'))+'\n').encode()
        try:
            append(args.dir/'samples.jsonl', data, 8*MIB, 5)
        except OSError as e:
            if emergency is None:
                emergency = Path(tempfile.mkdtemp(prefix='hascan-watch-',dir='/dev/shm'))
                print('log error {}, recording in {}'.format(e.errno,emergency), file=sys.stderr)
            record['disk_log_errno'] = e.errno
            append(emergency/'samples.jsonl', (json.dumps(record)+'\n').encode(), MIB, 1)
        time.sleep(max(1, t+args.interval-time.monotonic()))


if __name__ == '__main__':
    main()
