"""Remove what a throw-away Claude TUI run leaves behind: the folder-trust entry in
~/.claude.json (only that one key) and the folder's transcript directory."""
import json, os, shutil, sys

d = sys.argv[1]  # canonical path of the temp dir
p = os.path.expanduser("~/.claude.json")
raw = open(p, encoding="utf-8").read()
cfg = json.loads(raw)
if d in cfg.get("projects", {}):
    del cfg["projects"][d]
    tmp = p + ".fleetly-tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        f.write(json.dumps(cfg, indent=2, ensure_ascii=False) + ("\n" if raw.endswith("\n") else ""))
    os.chmod(tmp, os.stat(p).st_mode & 0o777)
    os.replace(tmp, p)
proj = os.path.expanduser("~/.claude/projects/") + "".join(c if c.isalnum() else "-" for c in d)
if os.path.isdir(proj):
    shutil.rmtree(proj)
