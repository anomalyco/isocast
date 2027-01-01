import json, sys
from pathlib import Path
t = Path(sys.argv[1])
def note(s):
    print("::error::" + s[:3900].replace("%", "%25").replace("\r", "").replace("\n", "%0A"))
for n in range(1, 6):
    try:
        r = json.loads((t / f"r{n}.json").read_text())
        row = [x for x in r["scenarios"] if x["name"] == "scene_sound"][0]
        ev = row.get("evidence", {})
        head = f"run{n} {row.get('status')} {str(row.get('reason'))[:300]} marks={ev.get('marks')}\n"
        for f, d in ev.get("live_mix", {}).items():
            d = dict(d); tr = d.pop("trace", "")
            head += f"{f} {json.dumps(d)}\n" + (tr[:1500] + "\n" if f.endswith("flv") else "")
        head += "final=" + json.dumps(ev.get("final"))[:900] + "\nrec=" + json.dumps(ev.get("rec"))[:600]
        note(head)
    except Exception as x:
        note(f"run{n} {x!r}")
logs = [p for p in t.glob("r1/**/*") if p.is_file() and (p.suffix in (".log", ".jsonl"))]
note("\n".join(f"{p.name}: " + p.read_text(errors="replace")[-700:] for p in logs[:6]) or "no logs")
