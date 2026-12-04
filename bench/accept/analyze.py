"""Summarize a live run: cua tool calls, response sizes, result.

Reads `claude -p --output-format stream-json` or `codex exec --json` output (the format is detected).
"""
import json
import sys


def events(path):
    for line in open(path, encoding='utf-8', errors='replace'):
        line = line.strip()
        if line:
            try:
                yield json.loads(line)
            except json.JSONDecodeError:
                continue


def text_of(content):
    if isinstance(content, list):
        return ''.join(x.get('text', '') for x in content if isinstance(x, dict))
    return str(content or '')


def claude(evs):
    """(name, arguments, result text, is_error) per call; final text; usage line."""
    calls, results, final, tools = [], {}, None, []
    for ev in evs:
        t = ev.get('type')
        if t == 'system' and ev.get('subtype') == 'init':
            tools = ev.get('tools', [])
        elif t == 'assistant':
            for c in ev.get('message', {}).get('content', []):
                if c.get('type') == 'tool_use':
                    calls.append((c.get('id'), c.get('name'), c.get('input')))
        elif t == 'user':
            content = ev.get('message', {}).get('content', [])
            for c in content if isinstance(content, list) else []:
                if c.get('type') == 'tool_result':
                    results[c.get('tool_use_id')] = (text_of(c.get('content')), bool(c.get('is_error')))
        elif t == 'result':
            final = ev
    print('tools offered:', [x for x in tools if 'cua' in x], 'other tools:', len([x for x in tools if 'cua' not in x]))
    rows = [(name, inp, *results.get(cid, ('', False))) for cid, name, inp in calls]
    summary = None
    if final:
        u = final.get('usage') or {}
        summary = (final.get('result') or '', f"turns {final.get('num_turns')}, {final.get('duration_ms')} ms, ${final.get('total_cost_usd')}, "
                   f"input {u.get('input_tokens')} + cache {u.get('cache_read_input_tokens')}/{u.get('cache_creation_input_tokens')}, output {u.get('output_tokens')}")
    return rows, summary


def codex(evs):
    rows, last, usage = [], '', None
    for ev in evs:
        it = ev.get('item') or {}
        if ev.get('type') == 'item.completed' and it.get('type') == 'mcp_tool_call':
            res = it.get('result') or {}
            err = it.get('error')
            text = text_of(res.get('content')) or (err or {}).get('message', '')
            # codex exec --json does not pass the result's isError on; a failed act says so in its first line.
            failed_step = text.startswith('step ') and ' failed' in text.splitlines()[0]
            rows.append((f"{it.get('server')}.{it.get('tool')}", it.get('arguments'), text, bool(err) or failed_step))
        elif ev.get('type') == 'item.completed' and it.get('type') == 'agent_message':
            last = it.get('text', '')
        elif ev.get('type') == 'turn.completed':
            u = ev.get('usage') or {}
            usage = f"input {u.get('input_tokens')} (cached {u.get('cached_input_tokens')}), output {u.get('output_tokens')}"
    return rows, (last, usage) if usage else None


def main():
    evs = list(events(sys.argv[1]))
    rows, summary = codex(evs) if any(e.get('type') == 'thread.started' for e in evs) else claude(evs)
    total = 0
    for i, (name, inp, text, err) in enumerate(rows, 1):
        size = len(text.encode('utf-8'))
        total += size
        args = json.dumps(inp, ensure_ascii=False)
        print(f'{i}. {name} {"ERROR " if err else ""}in={len(args)}B out={size}B :: {args[:160]}')
        print('   ->', text.replace('\n', ' | ')[:220])
    cua = [r for r in rows if 'cua' in r[0]]
    print(f'cua calls: {len(cua)} of {len(rows)}; cua response bytes {total} (~{total // 3} tokens at bytes/3); errors {sum(1 for r in rows if r[3])}')
    if summary:
        print('result:', summary[0][:300])
        print(summary[1])


if __name__ == '__main__':
    main()
