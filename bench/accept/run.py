"""Live acceptance: the reference shop task done by a real MCP client through cua-mcp.

Starts the shop fixture and the FocusWatchdog (cua-bench), runs the client with only the cua tools on
its own cua-mcp instance (HTTP off), then prints the watchdog verdict and the call-by-call analysis,
and stops what it started.

Usage: python bench/accept/run.py [--client claude|codex] [--model NAME]
- claude: `claude -p`, built-in tools off, project settings only.
- codex: `codex exec`, the user's config.toml ignored, read-only sandbox, nothing saved.
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
RELEASE = os.path.join(ROOT, 'target', 'release')
BENCH = os.path.join(RELEASE, 'cua-bench.exe')
MCP = os.path.join(RELEASE, 'cua-mcp.exe')


def opt(name, default=None):
    return sys.argv[sys.argv.index(name) + 1] if name in sys.argv else default


def stop_instance(instance):
    """Stop this run's cua-mcp master (only the one with our instance name)."""
    ps = (
        "Get-CimInstance Win32_Process -Filter \"Name='cua-mcp.exe'\" | "
        f"Where-Object {{ $_.CommandLine -like '*--instance {instance}*' }} | "
        "ForEach-Object { Stop-Process -Id $_.ProcessId -Force }"
    )
    subprocess.run(['powershell', '-NoProfile', '-Command', ps], check=False)


def codex_exe():
    """The npm `codex` shim is a .cmd; run its script with node instead, so no cmd.exe parses the args."""
    shim = shutil.which('codex')
    script = os.path.join(os.path.dirname(shim or ''), 'node_modules', '@openai', 'codex', 'bin', 'codex.js')
    return [shutil.which('node'), script] if shim and os.path.exists(script) else [shim or 'codex']


def claude_cmd(work, env, model):
    cfg = {'mcpServers': {'cua': {'command': MCP, 'args': ['stdio'], 'env': env}}}
    mcp_json = os.path.join(work, 'mcp.json')
    with open(mcp_json, 'w', encoding='utf-8') as f:
        json.dump(cfg, f)
    cmd = [shutil.which('claude') or 'claude', '-p', '--mcp-config', mcp_json, '--strict-mcp-config', '--tools', '', '--allowedTools', 'mcp__cua',
           '--output-format', 'stream-json', '--verbose', '--no-session-persistence', '--setting-sources', 'project']
    return cmd + (['--model', model] if model else [])


def codex_cmd(work, env, model):
    # TOML literal strings ('...') keep Windows paths as they are.
    table = '{' + ', '.join(f"{k}='{v}'" for k, v in env.items()) + '}'
    cmd = codex_exe() + ['exec', '--json', '--ephemeral', '--skip-git-repo-check', '--ignore-user-config', '-s', 'read-only', '-C', work,
           '-c', 'approval_policy="never"',
           '-c', f"mcp_servers.cua.command='{MCP}'", '-c', 'mcp_servers.cua.args=["stdio"]', '-c', f'mcp_servers.cua.env={table}',
           # Calls to this one server need no approval; everything else still does (and fails under "never").
           '-c', 'mcp_servers.cua.default_tools_approval_mode="approve"']
    return cmd + (['-m', model] if model else []) + ['-']


def main():
    client = opt('--client', 'claude')
    model = opt('--model')
    instance = f'cua-accept-{client}'
    work = tempfile.mkdtemp(prefix=f'cua-accept-{client}-')
    site = subprocess.Popen([BENCH, 'site'], stdout=subprocess.PIPE, text=True)
    url = site.stdout.readline().strip()
    stop_file = os.path.join(work, 'watch.stop')
    watch = subprocess.Popen([BENCH, 'watch', stop_file, '900'], stdout=subprocess.PIPE, text=True)
    env = {'CUA_INSTANCE': instance, 'CUA_DATA_DIR': os.path.join(work, 'data'), 'CUA_HTTP_PORT': '0'}
    cmd = codex_cmd(work, env, model) if client == 'codex' else claude_cmd(work, env, model)
    with open(os.path.join(HERE, 'prompt.txt'), encoding='utf-8') as f:
        prompt = f.read().replace('{URL}', url)
    out = os.path.join(work, 'run.jsonl')
    t0 = time.time()
    try:
        with open(out, 'w', encoding='utf-8') as o:
            subprocess.run(cmd, input=prompt, stdout=o, stderr=subprocess.DEVNULL, text=True, encoding='utf-8', check=False)
        print(f'{client} finished in {time.time() - t0:.0f} s; transcript {out}')
    finally:
        open(stop_file, 'w').close()
        print(watch.communicate(timeout=30)[0].strip())
        site.kill()
        stop_instance(instance)
    subprocess.run([sys.executable, '-I', os.path.join(HERE, 'analyze.py'), out], check=False)


if __name__ == '__main__':
    main()
