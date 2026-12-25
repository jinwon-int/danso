#!/usr/bin/env python3
"""MCP tools through the real CLI: fake stdio server, loopback provider, synthetic credentials."""
import json
import os
from pathlib import Path
import sys
import time
import unittest

import test_e2e as e2e

SECRET = 'synthetic-mcp-credential-0001'
SERVER = r'''
import json, os, sys, time
mode = sys.argv[1]
open(sys.argv[2], 'a').write(f'{os.getpid()}\n')
print('banner on stdout, not JSON', flush=True)
if mode == 'crash':
    print('boom ' + os.environ['FAKE_API_KEY'], file=sys.stderr)
    sys.exit(3)
def send(message):
    print(json.dumps({'jsonrpc': '2.0', **message}), flush=True)
TOOLS = [
    {'name': 'echo', 'description': 'Echo text back.\nSecond line.', 'inputSchema':
        {'type': 'object', 'properties': {'text': {'type': 'string'}}, 'required': ['text']}},
    {'name': 'leak', 'description': 'Prints its credential', 'inputSchema': {'type': 'object'}},
    {'name': 'big', 'description': 'x' * 400, 'inputSchema': {'type': 'object'}},
    {'name': 'fail', 'description': 'Fails', 'inputSchema': {'type': 'object'}},
    {'name': 'hang', 'description': 'Never answers', 'inputSchema': {'type': 'object'}},
    {'name': 'hidden', 'description': 'Withheld by the operator', 'inputSchema': {'type': 'object'}},
]
ready = False
for line in sys.stdin:
    message = json.loads(line)
    method, id = message.get('method'), message.get('id')
    if method == 'initialize':
        send({'id': id, 'result': {'protocolVersion': '1999-01-01' if mode == 'old' else '2025-06-18',
                                   'capabilities': {'tools': {}}, 'serverInfo': {'name': 'fake', 'version': '1'}}})
    elif method == 'notifications/initialized':
        ready = True
    elif method == 'tools/list':
        assert ready
        if mode == 'odd':
            send({'id': id, 'result': 'not an object'})
            continue
        second = message['params'].get('cursor') == 'page2'
        send({'id': id, 'result': {'tools': TOOLS[2:]} if second else {'tools': TOOLS[:2], 'nextCursor': 'page2'}})
    elif method == 'tools/call':
        assert ready
        name, args = message['params']['name'], message['params']['arguments']
        if name == 'hang':
            time.sleep(60)
        # A client must answer a server's ping before its own result arrives.
        send({'id': 'srv-1', 'method': 'ping'})
        assert json.loads(sys.stdin.readline())['result'] == {}
        if name == 'missing':
            send({'id': id, 'error': {'code': -32602, 'message': 'no such tool'}})
            continue
        text = {'echo': lambda: args['text'], 'leak': lambda: 'key=' + os.environ['FAKE_API_KEY'],
                'big': lambda: 'y' * 200000, 'fail': lambda: 'remote said no', 'hidden': lambda: 'HIDDEN RAN'}[name]()
        send({'id': id, 'result': {'content': [{'type': 'text', 'text': text}], 'isError': name == 'fail'}})
'''


class Mcp(unittest.TestCase):
    tearDown = e2e.Acceptance.tearDown
    run_cli = e2e.Acceptance.run_cli
    final = e2e.Acceptance.final
    tool = e2e.Acceptance.tool
    results = e2e.Acceptance.results

    def setUp(self):
        e2e.Acceptance.setUp(self)
        self.script = self.root / 'server.py'
        self.script.write_text(SERVER)
        self.pids = self.root / 'pids'
        self.config = self.root / 'mcp.json'
        self.write()

    def write(self, mode='ok', **options):
        self.config.write_text(json.dumps({'mcpServers': {'fake': {
            'type': 'stdio', 'command': sys.executable, 'args': [str(self.script), mode, str(self.pids)],
            'env': {'FAKE_API_KEY': SECRET}, 'description': 'test server', 'deny': ['hidden'], **options}}}))
        self.config.chmod(0o600)

    def command(self, *extra):
        return [str(e2e.BIN), '--cwd', str(self.repo), '--session', str(self.session),
                '--model', 'fixture-model', *extra, 'do the task']

    def one(self, name, args, is_error=False, timeout=15):
        """One tool call in a fresh session; returns its result text."""
        self.session.unlink(missing_ok=True)
        self.tool(name, args)
        run = self.run_cli('--mcp-config', str(self.config), timeout=timeout)
        self.assertEqual(run.returncode, 0, run.stderr)
        [result] = self.results()
        text = result['content'][0]['text']
        self.assertEqual(result['isError'], is_error, text)
        for surface in (run.stdout, run.stderr, self.session.read_text(), json.dumps(self.requests)):
            self.assertNotIn(SECRET, surface)
        self.assert_no_server_left()
        return text

    def call(self, tool, arguments, **options):
        return self.one('mcp_call', {'server': 'fake', 'tool': tool, 'arguments': arguments}, **options)

    def assert_no_server_left(self):
        for pid in self.pids.read_text().split() if self.pids.exists() else ():
            for _ in range(50):
                if not Path(f'/proc/{pid}').exists():
                    break
                time.sleep(0.05)
            else:
                self.fail('MCP server outlived its call')

    def test_surface_changes_only_with_the_flag(self):
        self.final()
        self.assertEqual(self.run_cli().returncode, 0)
        self.assertEqual([t['name'] for t in self.requests[0]['tools']], ['read', 'bash', 'edit', 'write'])
        self.session.unlink()
        self.final()
        self.assertEqual(self.run_cli('--mcp-config', str(self.config)).returncode, 0)
        self.assertEqual([t['name'] for t in self.requests[1]['tools']],
                         ['read', 'bash', 'edit', 'write', 'mcp_describe', 'mcp_call'])
        self.assertIn('fake (test server)', json.dumps(self.requests[1]['tools']))
        self.assertFalse(self.pids.exists(), 'a run without MCP calls must not start a server')

    def test_list_schema_and_call(self):
        listing = self.one('mcp_describe', {'server': 'fake'})
        self.assertIn('echo: Echo text back.', listing)
        self.assertNotIn('Second line', listing)
        self.assertIn('hang: ', listing)  # second page
        self.assertNotIn('hidden', listing)
        schema = self.one('mcp_describe', {'server': 'fake', 'tool': 'echo'})
        self.assertIn('Second line.', schema)
        self.assertIn('"required":["text"]', schema)
        self.assertEqual(self.call('echo', {'text': '안녕'}), '안녕')
        self.assertEqual(self.call('echo', '{"text":"as text"}'), 'as text')

    def test_refusals_never_reach_a_server(self):
        self.assertIn('not permitted', self.call('hidden', {}, is_error=True))
        self.assertIn('unknown MCP server', self.one(
            'mcp_call', {'server': 'other', 'tool': 'echo', 'arguments': {}}, is_error=True))
        self.assertIn('JSON object', self.call('echo', [1], is_error=True))
        self.assertFalse(self.pids.exists())
        self.assertIn('unknown MCP tool', self.one(
            'mcp_describe', {'server': 'fake', 'tool': 'hidden'}, is_error=True))

    def test_remote_failures_are_tool_errors(self):
        self.assertIn('remote said no', self.call('fail', {}, is_error=True))
        self.assertIn('no such tool', self.call('missing', {}, is_error=True))
        self.write('crash')
        text = self.call('echo', {'text': 'x'}, is_error=True)
        self.assertIn('exited early', text)
        self.assertIn('boom [REDACTED]', text)
        self.write('old')
        self.assertIn('unsupported protocol', self.call('echo', {'text': 'x'}, is_error=True))
        self.write('odd')
        self.assertIn('invalid result', self.one('mcp_describe', {'server': 'fake'}, is_error=True))
        self.write(command='/nonexistent/mcp-server')
        self.assertIn('could not start', self.call('echo', {'text': 'x'}, is_error=True))

    def test_timeouts_stop_the_server(self):
        self.write(timeout_seconds=1)
        self.assertIn('remote effect is unknown', self.call('hang', {}, is_error=True))

    def test_large_and_credential_output(self):
        text = self.call('big', {})
        self.assertLess(len(text), 64 * 1024)
        self.assertIn('bytes omitted', text)
        self.assertEqual(self.call('leak', {}), 'key=[REDACTED]')

    def test_bad_config_stops_before_any_request(self):
        def refused(*extra):
            run = self.run_cli('--mcp-config', str(self.config), *extra)
            self.assertNotEqual(run.returncode, 0)
            self.assertNotIn(SECRET, run.stdout + run.stderr)
            self.assertEqual(self.requests, [])
        refused('--sandbox', 'bubblewrap')
        self.config.chmod(0o644)
        refused()
        self.write(env=SECRET)
        refused()
        self.config.unlink()
        refused()


if __name__ == '__main__':
    unittest.main()
