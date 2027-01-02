#!/usr/bin/env python3
"""Stream a hostwatch directory, including rotated logs, without loading it into RAM."""
import argparse
import json
from pathlib import Path
import re


def samples(folder):
    path = folder / 'samples.jsonl'
    files = [Path(str(path)+'.'+str(i)) for i in range(5,0,-1)] + [path]
    for f in files:
        if not f.exists():
            continue
        with f.open(errors='replace') as src:
            for line in src:
                try:
                    yield json.loads(line)
                except ValueError:
                    continue  # partial writes during ENOSPC, restart or concurrent append


def report(folder, since='', until=''):
    low, high, old = {}, {}, {}
    groups = {}
    count = 0

    def record(table, key, value):
        if value is None:
            return
        if key not in table or (value < table[key][0] if table is low else value > table[key][0]):
            table[key] = (value, when)

    for r in samples(folder):
        when = r['utc']
        if when < since or (until and when > until):
            continue
        if not count:
            first = when
        count += 1
        mem = r['mem_kb']
        for k in ('MemAvailable','SwapFree'):
            if k in mem:
                record(low, k+' MiB', round(mem[k]/1024, 1))
        for path, fs in r['fs'].items():
            record(low, path+' available MiB', fs.get('free_mb'))
            if fs.get('inodes'):
                record(low, path+' free inodes', fs.get('inodes_free'))
        for key in ('busy_pct','iowait_pct','steal_pct','blocked','interval_s'):
            record(high,key,r.get(key))
        for k,v in r['psi10'].items():
            record(high,'PSI '+k+' avg10 %',v)
        for dev, stats in r['io'].items():
            for k in ('await_ms','avg_queue','inflight','write_mb_s','busy_pct'):
                record(high,dev+' '+k,stats.get(k))
        current = {}
        for p in r['procs']:
            if re.search('hascan|hacash|fullnode',p['name'],re.I):
                label = '{}[{}] '.format(p['name'],p['pid'])
                record(high,label+'RSS MiB',p['rss_mb'])
                for k in ('RssAnon','RssFile','VmSwap','VmHWM'):
                    if k in p:
                        record(high,label+k+' MiB',round(p[k]/1024,1))
                group = p.get('cgroup')
                if group:
                    current[group['path']] = group
        for path,group in current.items():
            for key in ('current','anon','file','file_dirty','swap.current'):
                if key in group:
                    record(high,'cgroup '+path+' '+key+' MiB',round(group[key]/1048576,1))
            if path in groups and old['boot']==r['boot']:
                for key,value in group['events'].items():
                    delta = value - groups[path]['events'].get(key,value)
                    if delta > 0:
                        record(high,'cgroup '+path+' '+key+' per interval',delta)
        groups = current
        if 'disk_log_errno' in r:
            record(high,'log write errno',r['disk_log_errno'])
        if old and old['boot'] == r['boot']:
            for field, names in [('vm',('oom_kill','pswpin','pswpout','pgmajfault')),
                                 ('net',('ListenDrops','ListenOverflows'))]:
                for k in names:
                    if k in r[field] and k in old[field]:
                        delta = r[field][k]-old[field][k]
                        record(high,k+' per interval',delta)
                        if k=='oom_kill' and delta>0:
                            print('OOM kills +{} between {} and {}'.format(delta,old['utc'],when))
        elif old:
            print('New boot at or before',when)
        old = r

    if not count:
        raise SystemExit('No matching samples')
    print('{} samples from {} to {}'.format(count,first,old['utc']))
    for kind,table in [('min',low),('max',high)]:
        for k,(v,t) in sorted(table.items()):
            print('{:3} {:40} {:>10}  {}'.format(kind,k,v,t))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('folder', nargs='?', type=Path, default=Path.home()/'.hascan-watch')
    parser.add_argument('--since',help='UTC timestamp, e.g. 2027-01-01T13:30:00Z',default='')
    parser.add_argument('--until',help='UTC timestamp, inclusive',default='')
    args = parser.parse_args()
    report(args.folder, args.since, args.until)
