#!/usr/bin/env python3
"""Explicit worker subset or full host development checks. No live provider calls."""
import argparse
from pathlib import Path
import json
import subprocess
import sys

ROOT = Path(__file__).resolve().parent.parent
WORKER_TESTS = ('test_live_acceptance.Safety', 'test_live_acceptance.FailureReporting', 'test_dev_check', 'test_worker_checks')
# The Python suites every host gate runs. `test_merge_queue.py` asserts that
# `.github/workflows/ci.yml` runs exactly this set, so a suite added here
# cannot silently stay out of CI (#154).
HOST_SUITES = ('test_e2e.py', 'test_memory.py', 'test_compaction.py', 'test_providers.py',
               'test_live_acceptance.py', 'test_dev_check.py', 'test_worker_checks.py', 'test_dev_check_host.py', 'test_ccc_node.py', 'test_progress.py', 'test_harness_eval.py', 'test_eval_case.py', 'test_eval_dispatch.py', 'test_host_execution.py', 'test_chatgpt.py', 'test_chatgpt_refresh.py', 'test_mcp.py')


def commands(profile):
    if profile == 'worker':
        return [[sys.executable, 'worker_checks.py', *WORKER_TESTS]]
    if profile != 'host':
        raise ValueError('unknown development check profile')
    # --workspace: the root manifest is itself a package, so without it
    # clippy and test resolve to the root only and every unit test in
    # crates/* is skipped while the gate reports green (#154).
    return [['cargo', 'fmt', '--check'],
            ['cargo', 'clippy', '--locked', '--workspace', '--all-targets', '--', '-D', 'warnings'],
            ['cargo', 'test', '--locked', '--workspace'], ['cargo', 'build', '--locked'],
            ['cargo', 'check', '--locked', '--no-default-features'],
            ['cargo', 'build', '--release', '--locked'],
            *[[sys.executable, f'scripts/{name}'] for name in HOST_SUITES]]


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--profile', choices=('worker', 'host'), required=True)
    parser.add_argument('--json', action='store_true', help='worker-only structured test receipt on stdout')
    parser.add_argument('--list', action='store_true', dest='list',
                        help='print the planned commands as JSON without running anything')
    args = parser.parse_args(argv)
    if args.json and args.profile != 'worker':
        parser.error('--json supports the worker profile only')
    if args.json and args.list:
        parser.error('--list is mutually exclusive with --json')
    if args.list:
        cwd = ROOT / 'scripts' if args.profile == 'worker' else ROOT
        print(json.dumps({
            'profile': args.profile,
            'executed': False,
            'commands': [{'argv': list(command), 'cwd': str(cwd)} for command in commands(args.profile)],
        }, indent=2))
        return 0
    if args.json:
        pass
    elif args.profile == 'worker':
        print('WORKER SUBSET ONLY: Python safety/failure-report/profile unit tests. '
              'Rust and sandbox integration checks are NOT run; host checks remain required.', flush=True)
    else:
        print('HOST CHECKS: Rust toolchain and functioning bubblewrap required. No fallback or live calls.', flush=True)
    for command in commands(args.profile):
        if args.json:
            command = [*command, '--json']
        try:
            result = subprocess.run(command, cwd=ROOT / 'scripts' if args.profile == 'worker' else ROOT)
        except OSError:
            print('FAIL: check could not start; verify the required host toolchain/environment.', file=sys.stderr)
            return 1
        if result.returncode:
            print('FAIL: development check stopped; no remaining checks were run.', file=sys.stderr)
            return 1
    if not args.json:
        print(f'PASS: {args.profile} checks only.', flush=True)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
