import contextlib
import io
import json
from pathlib import Path
import tempfile
import unittest

import monitor
import report


class HostTests(unittest.TestCase):
    def test_memory_group(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            group = root/'unit'
            group.mkdir()
            (root/'cgroup').write_text('0::/unit\n')
            (group/'memory.current').write_text('8192\n')
            (group/'memory.max').write_text('max\n')
            (group/'memory.stat').write_text('anon 4096\nfile 4096\n')
            (group/'memory.events').write_text('max 9\noom_kill 1\n')
            self.assertEqual(monitor.memory_group(root,root), dict(
                path='unit',current=8192,max='max',anon=4096,file=4096,
                events=dict(max=9,oom_kill=1)))
            (root/'cgroup').write_text('0::/../unit\n')
            self.assertFalse(monitor.memory_group(root,root))

    def test_two_live_samples(self):
        previous = {}
        first = monitor.sample(previous)
        second = monitor.sample(previous)
        self.assertIn('/', first['fs'])
        self.assertIn('MemTotal', first['mem_kb'])
        self.assertIn('iowait_pct', second)
        self.assertIn('procs', second)
        json.dumps(second)

    def test_io_measures_completed_requests(self):
        before = {'vda': [0]*11}
        after = {'vda': [2,0,4096,40,3,0,8192,60,1,1800,3000]}
        io_stats = monitor.io_stats(before, after, 2)['vda']
        self.assertEqual(io_stats, dict(inflight=1, read_mb_s=1, write_mb_s=2,
                                        busy_pct=90,avg_queue=1.5,await_ms=20))
        self.assertNotIn('await_ms', monitor.io_stats(after, after, 1)['vda'])

    def test_rotation_partial_writes_and_reboot(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            path = folder / 'samples.jsonl'
            for i, (boot, kills) in enumerate([('a',0),('a',2),('b',5),('b',5)]):
                record = dict(utc=str(i),boot=boot,vm=dict(oom_kill=kills),
                              mem_kb={},io={},psi10={},fs={},net={},procs=[])
                monitor.append(path,(json.dumps(record)+'\n').encode(),1,3)
            with path.open('ab') as f:
                f.write(b'{"incomplete":')
            self.assertEqual([r['utc'] for r in report.samples(folder)],list('0123'))
            with contextlib.redirect_stdout(io.StringIO()) as out:
                report.report(folder)
            self.assertIn('OOM kills +2',out.getvalue())
            self.assertEqual(out.getvalue().count('OOM kills'),1)
            self.assertIn('New boot',out.getvalue())
            monitor.append(path,b'{}\n',1,3)
            self.assertEqual(len(list(folder.iterdir())),4)


if __name__=='__main__':
    unittest.main()
