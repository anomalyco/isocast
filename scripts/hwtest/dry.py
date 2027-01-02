import glob, subprocess, tarfile, zipfile, tempfile, os, sys
d = tempfile.mkdtemp(prefix='h', dir=None if os.name=='nt' else '/tmp')
a = glob.glob('kits/isocast-hwtest-*')[0]
(zipfile.ZipFile(a) if a.endswith('zip') else tarfile.open(a)).extractall(d)
exe = os.path.join(d, 'hwprobe.exe' if os.name=='nt' else 'hwprobe')
r = subprocess.run([exe, d, '--quick'], cwd=d, capture_output=True, text=True, timeout=900)
def note(s): print('::warning::' + s[:3800].replace('%','%25').replace('\r','').replace('\n','%0A'))
note(f"size={os.path.getsize(a)} rc={r.returncode}\n" + r.stdout)
if r.returncode: note(r.stderr[-1500:])
