import glob, json, os, subprocess as sp, sys, tarfile, tempfile, time, zipfile, signal, shutil
WIN = os.name == 'nt'; MAC = sys.platform == 'darwin'
out = os.path.abspath('dryout'); os.makedirs(out, exist_ok=True)
log = []
def say(*a):
    s = ' '.join(str(x) for x in a); print(s, flush=True); log.append(s)
def note(s, kind='warning'):
    print(f'::{kind}::' + s[:3800].replace('%', '%25').replace('\r', '').replace('\n', '%0A'), flush=True)
d = tempfile.mkdtemp(prefix='isocast-hw.', dir=None if WIN else '/tmp')
for a in glob.glob('kits/isocast-hwtest-*'):
    say(a, os.path.getsize(a))
    dest = os.path.join(d, 'app') if '-app-' in a else d
    os.makedirs(dest, exist_ok=True)
    (zipfile.ZipFile(a) if a.endswith('zip') else tarfile.open(a)).extractall(dest)
if not (WIN or MAC):
    note('\n'.join(log)); sys.exit(0)
ext = '.exe' if WIN else ''
lf = open(os.path.join(out, 'probe.log'), 'w')
p = sp.Popen([os.path.join(d, 'hwprobe' + ext), d, '--hands-on'], cwd=d, stdin=sp.DEVNULL, stdout=lf, stderr=lf)
def find():
    g = glob.glob(os.path.join(d, 'run-*', 'handson', 'prompt.json'))
    return g[0] if g else None
t0 = time.time()
while not find() and p.poll() is None and time.time() - t0 < 150: time.sleep(1)
pj = find()
def tail(f, n=1500):
    try: return open(f, errors='replace').read()[-n:]
    except Exception: return ''
def shot(name):
    f = os.path.join(out, name + '.png')
    try:
        if MAC: sp.run(['screencapture', '-x', f], timeout=20)
        else: sp.run(['powershell', '-NoProfile', '-Command', f"Add-Type -AssemblyName System.Windows.Forms,System.Drawing; $b=[System.Windows.Forms.Screen]::PrimaryScreen.Bounds; $i=New-Object System.Drawing.Bitmap $b.Width,$b.Height; $g=[System.Drawing.Graphics]::FromImage($i); $g.CopyFromScreen($b.Location,[System.Drawing.Point]::Empty,$b.Size); $i.Save('{f}')"], timeout=30)
    except Exception as e: say('shot', e)
if pj:
    ho = os.path.dirname(pj); run = os.path.dirname(ho); sock = os.path.join(run, 'test.sock')
    def rpc(m, params=None):
        try:
            r = sp.run([os.path.join(d, 'isocast-ctl' + ext), '--json', '--no-start', '--socket', sock, 'call', m, json.dumps(params or {})], capture_output=True, text=True, timeout=50)
            return (r.stdout + r.stderr).strip()
        except Exception as e: return str(e)
    def prompt():
        for _ in range(10):
            try: return json.load(open(pj))
            except Exception: time.sleep(.3)
        return {}
    def answer(i, a='yes'):
        say(f"[{i}] {prompt().get('observed')}")
        open(os.path.join(ho, 'answer.txt'), 'w').write(f'{i} {a}')
        for _ in range(30):
            time.sleep(.5)
            if prompt().get('id') != i: return
        say('no advance from', i)
    time.sleep(15); shot('1-start')
    if MAC:
        say('perms', rpc('permissions')[:600])
        sp.run(['osascript', '-e', 'tell application "System Events" to key code 53'], capture_output=True, timeout=20); time.sleep(2); shot('1-start-b')
    try:
        st = json.loads(rpc('status')); st = st.get('result', st)
        say('sources', json.dumps(st.get('engine', {}).get('sources'))[:1800])
    except Exception as e: say('status err', e, rpc('status')[:500])
    answer('screen'); answer('camera'); answer('audio')
    say('start', rpc('start')[:300]); time.sleep(6); say('stop', rpc('stop')[:200]); time.sleep(4)
    answer('recording')
    say('hotkeys', rpc('hotkeys_get')[:900])
    try:
        if MAC: say(sp.run(['osascript', '-e', 'tell application "System Events" to key code 38 using {control down, option down, shift down}'], capture_output=True, text=True, timeout=20))
        else:
            import ctypes; k = ctypes.windll.user32.keybd_event
            for c in (0x11, 0x12, 0x10, 0x4A): k(c, 0, 0, 0); time.sleep(.05)
            for c in (0x4A, 0x10, 0x12, 0x11): k(c, 0, 2, 0); time.sleep(.05)
    except Exception as e: say('key', e)
    time.sleep(3); say('after key', prompt().get('observed'))
    say('hk input', rpc('hotkeys_input', {'keys': 'ctrl+alt+shift+k', 'phase': 'press'})[:200]); rpc('hotkeys_input', {'keys': 'ctrl+alt+shift+k', 'phase': 'release'})
    time.sleep(2); answer('hotkey')
    time.sleep(8); shot('2-proj')
    say('projlist', rpc('projector_list')[:400]); say(rpc('projector_close', {'all': True})[:200]); time.sleep(3)
    answer('projector')
    time.sleep(10); shot('3-browser'); time.sleep(1.3); shot('3-browser-b')
    try:
        st = json.loads(rpc('status')); st = st.get('result', st)
        say('browser', [s for s in st.get('engine', {}).get('sources', []) if s.get('source') == 'browser'])
    except Exception as e: say(e)
    answer('browser'); time.sleep(2); answer('phone', 'skip'); time.sleep(2)
    for f in ('stderr.log', 'ui.log', 'bootstrap.log'): say(f, tail(os.path.join(run, f), 1200))
    for f in glob.glob(os.path.join(run, '*')):
        if os.path.isfile(f) and f.endswith(('.log', '.jsonl')): shutil.copy(f, out)
    if os.path.isdir(os.path.join(run, 'test.logs')): shutil.copytree(os.path.join(run, 'test.logs'), os.path.join(out, 'logs'), dirs_exist_ok=True)
    if MAC:
        sp.run(['pkill', '-TERM', '-f', d + '/app/.*Isocast Engine.app/Contents/MacOS/']); time.sleep(15)
        say('after restart', prompt().get('id'), rpc('status')[:200]); shot('4-restart')
        sp.run(['pkill', '-TERM', '-f', d + '/app/.*Hands-On.app/Contents/MacOS/isocast-ui'])
    else: sp.run(['taskkill', '/IM', 'isocast-ui.exe'], capture_output=True)
try: p.wait(40)
except Exception:
    say('probe did not exit'); p.kill()
say('rc', p.returncode)
rep = tail(os.path.join(d, 'isocast-handson.md'), 3500)
note(rep or tail(os.path.join(out, 'probe.log'), 3000))
txt = '\n'.join(log)
open(os.path.join(out, 'dry.log'), 'w').write(txt)
for i in range(0, min(len(txt), 15000), 3800): note(txt[i:i+3800])