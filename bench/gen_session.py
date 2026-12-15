#!/usr/bin/env python3
"""Generate a realistic 100k-message FreeHand session fixture (deterministic).

A "message" = one transcript.json item. Each turn contributes 4 items
(user, function_call, function_call_output, assistant message), so
--turns 25000 => 100,000 items. The journal carries the events the web UI
replays: user, reasoning, tool_call, tool_result, assistant, model_call,
turn_end (7 lines/turn). Bash outputs live in log/outputs/tNNN_c1.txt,
exactly where agent.rs out_path() puts them.

Layout mirrors src/session.rs create() + src/agent.rs save_transcript():
  $FREEHAND_HOME/sessions/<sid>/{session.json,config.json,prompt.md,
    transcript.json,messages.json,log/journal.jsonl,log/outputs/*,
    .state/meta.json,.state/transcript.last_good.json}
"""
import argparse, hashlib, json, os, random, shutil, sys

WORDS = ("session restore journal transcript history controller server agent "
         "token context compaction provider request response tool output "
         "file module function buffer parse serialize clone borrow thread "
         "lock cache index query result error retry timeout config").split()
CN = "恢复会话历史记录加载性能测量基准数据流解析序列化拷贝内存峰值"

def text(rng, target, cn_ratio=0.15):
    out, n = [], 0
    while n < target:
        if rng.random() < cn_ratio:
            s = "".join(rng.choice(CN) for _ in range(rng.randint(8, 24))) + "。"
        else:
            s = " ".join(rng.choice(WORDS) for _ in range(rng.randint(6, 14))) + "."
        out.append(s); n += len(s) + 1
    return " ".join(out)

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--home", required=True, help="FREEHAND_HOME to create")
    ap.add_argument("--turns", type=int, default=25000)
    ap.add_argument("--sid", default="bench100k")
    ap.add_argument("--seed", type=int, default=20261215)
    a = ap.parse_args()
    rng = random.Random(a.seed)
    home = os.path.abspath(a.home)
    proj = os.path.join(home, "proj"); os.makedirs(proj, exist_ok=True)
    d = os.path.join(home, "sessions", a.sid)
    if os.path.exists(d):
        shutil.rmtree(d)
    os.makedirs(os.path.join(d, "log", "outputs"))
    os.makedirs(os.path.join(d, ".state"))

    items, journal, messages = [], [], []
    ts = 1765000000.0
    for turn in range(1, a.turns + 1):
        ts += rng.uniform(20, 240)
        user = text(rng, rng.randint(60, 420))
        reason = text(rng, rng.randint(120, 600))
        cmd = f"grep -rn '{rng.choice(WORDS)}' src/{rng.choice(WORDS)}.rs | head -n {rng.randint(5,80)}"
        out_lines = [f"$ {cmd}"] + [
            f"src/{rng.choice(WORDS)}.rs:{rng.randint(1,5000)}: {text(rng, rng.randint(40,140), 0.05)}"
            for _ in range(rng.randint(4, 22))]
        output = "\n".join(out_lines) + "\n"
        outfile = os.path.join(d, "log", "outputs", f"t{turn:03d}_c1.txt")
        with open(outfile, "w") as f: f.write(output)
        reply = text(rng, rng.randint(200, 1600))
        call_id = f"call_{turn:06d}"
        args = json.dumps({"command": cmd, "description": "Search the codebase"},
                          ensure_ascii=False)
        items.append({"type": "message", "role": "user",
                      "content": [{"type": "input_text", "text": user}]})
        items.append({"type": "function_call", "name": "bash",
                      "call_id": call_id, "arguments": args})
        items.append({"type": "function_call_output", "call_id": call_id,
                      "output": output + f"\n[exit 0, {rng.uniform(0.1,2.0):.1f}s]"})
        items.append({"type": "message", "role": "assistant",
                      "content": [{"type": "output_text", "text": reply}]})
        def ev(kind, **kw):
            journal.append(json.dumps({"ts": round(ts, 3), "turn": turn,
                                       "kind": kind, **kw}, ensure_ascii=False))
        ev("user", text=user, images=0)
        ev("reasoning", text=reason)
        ev("tool_call", tool="bash", args=args)
        ev("tool_result", tool="bash", exit_code=0, killed=False,
           duration_s=round(rng.uniform(0.1, 2.0), 1),
           chars=len(output), output=outfile)
        ev("assistant", text=reply)
        ev("model_call", model="gpt-6.1-sol",
           input_tokens=rng.randint(2000, 90000),
           cached_tokens=rng.randint(0, 80000),
           output_tokens=rng.randint(100, 3000))
        ev("turn_end", status="replied", summary="")
        messages.append({"time": ts, "text": user[:120]})

    transcript = json.dumps({"items": items}, ensure_ascii=False, indent=1) + "\n"
    with open(os.path.join(d, "transcript.json"), "w") as f: f.write(transcript)
    shutil.copy(os.path.join(d, "transcript.json"),
                os.path.join(d, ".state", "transcript.last_good.json"))
    with open(os.path.join(d, "log", "journal.jsonl"), "w") as f:
        f.write("\n".join(journal) + "\n")
    meta = {"turn": a.turns, "status": "idle", "finish_summary": None,
            "transcript_sha": hashlib.sha256(transcript.encode()).hexdigest(),
            "transcript_edit_pending": False, "tool_calls": a.turns,
            "bash_calls": a.turns, "input_tokens": a.turns * 40000,
            "cached_tokens": a.turns * 30000, "output_tokens": a.turns * 1200,
            "t0": 1765000000.0, "elapsed_s": 3600.0}
    with open(os.path.join(d, ".state", "meta.json"), "w") as f:
        json.dump(meta, f, indent=1)
    config = {"model": "gpt-6.1-sol", "provider": "openai-responses",
              "api_base": "https://api.openai.com/v1", "auth": "none",
              "workdir": proj, "project_instructions": False}
    with open(os.path.join(d, "config.json"), "w") as f:
        json.dump(config, f, indent=1)
    info = {"id": a.sid, "cwd": proj, "project": proj,
            "created": "2026-12-15 12:00:00", "interactive": True,
            "title": "bench 100k"}
    with open(os.path.join(d, "session.json"), "w") as f:
        json.dump(info, f, indent=1)
    with open(os.path.join(d, "messages.json"), "w") as f:
        json.dump(messages, f, ensure_ascii=False)
    with open(os.path.join(d, "prompt.md"), "w") as f:
        f.write("You are a coding agent.\n")
    sizes = {}
    for root, _, files in os.walk(d):
        for fn in files:
            p = os.path.join(root, fn)
            key = os.path.relpath(p, d).split("/")[0]
            sizes[key] = sizes.get(key, 0) + os.path.getsize(p)
    print(json.dumps({"sid": a.sid, "turns": a.turns, "items": len(items),
                      "journal_lines": len(journal),
                      "transcript_bytes": len(transcript.encode()),
                      "journal_bytes": os.path.getsize(os.path.join(d, "log/journal.jsonl")),
                      "outputs_files": a.turns,
                      "outputs_bytes": sizes.get("log", 0),
                      "total_bytes": sum(sizes.values())}, indent=1))

if __name__ == "__main__":
    main()
