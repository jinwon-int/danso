#!/usr/bin/env python3
"""Offline GPT/GLM wire and runtime acceptance; real bubblewrap, fake keys."""
import copy
import http.server
import itertools
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time
import unittest

IDS = itertools.count()
BIN = Path(os.environ.get('DANSO_BIN', 'target/debug/danso')).resolve()


def response(provider, actions=(), text='done', reasoning=True):
    if provider == 'anthropic':
        content = []
        if text and not actions:
            content.append({'type': 'text', 'text': text})
        for i, (name, args) in enumerate(actions):
            content.append({'type': 'tool_use', 'id': f'call{i}', 'name': name, 'input': args})
        return {'model': 'fixture', 'role': 'assistant', 'content': content,
                'stop_reason': 'tool_use' if actions else 'end_turn',
                'usage': {'input_tokens': 10, 'output_tokens': 5,
                          'cache_read_input_tokens': 2,
                          'cache_creation_input_tokens': 0}}
    if provider == 'openai':
        serial = next(IDS)
        output = []
        if reasoning:
            output.append({'type': 'reasoning', 'id': f'rs_{serial}', 'summary': [], 'encrypted_content': 'opaque-fixture'})
        for i, (name, args) in enumerate(actions):
            output.append({'type': 'function_call', 'id': f'fc_{i}', 'call_id': f'call{i}',
                           'name': name, 'arguments': json.dumps(args), 'status': 'completed'})
        if not actions:
            output.append({'type': 'message', 'id': f'msg_{serial}', 'role': 'assistant', 'status': 'completed',
                           'content': [{'type': 'output_text', 'text': text, 'annotations': []}]})
        return {'model': 'fixture', 'status': 'completed', 'output': output,
                'usage': {'input_tokens': 10, 'output_tokens': 5, 'input_tokens_details': {'cached_tokens': 2}, 'total_tokens': 15}}
    message = {'role': 'assistant', 'content': None if actions else text}
    if reasoning:
        message['reasoning_content'] = 'fixture-reasoning'
    if actions:
        message['tool_calls'] = [{'type': 'function', 'id': f'call{i}',
                                 'function': {'name': name, 'arguments': json.dumps(args)}}
                                for i, (name, args) in enumerate(actions)]
    return {'model': 'fixture', 'choices': [{'index': 0, 'message': message,
             'finish_reason': 'tool_calls' if actions else 'stop'}],
            'usage': {'prompt_tokens': 10, 'completion_tokens': 5, 'prompt_tokens_details': {'cached_tokens': 2}, 'total_tokens': 15}}


def sse(event, payload):
    prefix = f'event: {event}\n' if event else ''
    data = payload if isinstance(payload, str) else json.dumps(payload, separators=(',', ':'))
    return (prefix + f'data: {data}\n\n').encode()


def split_text(text):
    if len(text) > 100_000:
        return []
    midpoint = max(1, len(text) // 2)
    return [text[:midpoint], text[midpoint:]] if text[midpoint:] else [text]


def anthropic_stream(value):
    frames = [sse('message_start', {
        'type': 'message_start',
        'message': {'model': value.get('model', 'fixture'), 'role': 'assistant', 'content': [],
                    'usage': {'input_tokens': value['usage']['input_tokens'],
                              'cache_read_input_tokens': value['usage'].get('cache_read_input_tokens', 0),
                              'cache_creation_input_tokens': value['usage'].get('cache_creation_input_tokens', 0)}},
    })]
    for index, block in enumerate(value['content']):
        if block['type'] == 'text':
            frames.append(sse('content_block_start', {'type': 'content_block_start', 'index': index,
                                                       'content_block': {'type': 'text', 'text': ''}}))
            for text in split_text(block['text']) or [block['text']]:
                frames.append(sse('content_block_delta', {'type': 'content_block_delta', 'index': index,
                                                           'delta': {'type': 'text_delta', 'text': text}}))
        else:
            frames.append(sse('content_block_start', {'type': 'content_block_start', 'index': index,
                                                       'content_block': {'type': 'tool_use', 'id': block['id'],
                                                                         'name': block['name'], 'input': {}}}))
            raw = json.dumps(block['input'], separators=(',', ':'))
            for part in split_text(raw) or [raw]:
                frames.append(sse('content_block_delta', {'type': 'content_block_delta', 'index': index,
                                                           'delta': {'type': 'input_json_delta',
                                                                     'partial_json': part}}))
        frames.append(sse('content_block_stop', {'type': 'content_block_stop', 'index': index}))
    frames.append(sse('message_delta', {'type': 'message_delta',
                                        'delta': {'stop_reason': value['stop_reason']},
                                        'usage': {'output_tokens': value['usage']['output_tokens']}}))
    frames.append(sse('message_stop', {'type': 'message_stop'}))
    return b''.join(frames)


def openai_stream(value):
    frames = []
    for index, item in enumerate(value.get('output', [])):
        if item.get('type') == 'message':
            for text in item.get('content', []):
                if text.get('type') == 'output_text':
                    for part in split_text(text['text']):
                        frames.append(sse('response.output_text.delta', {
                            'type': 'response.output_text.delta', 'output_index': index,
                            'delta': part}))
        elif item.get('type') == 'function_call':
            raw = item.get('arguments', '')
            for part in split_text(raw) or [raw]:
                frames.append(sse('response.function_call_arguments.delta', {
                    'type': 'response.function_call_arguments.delta', 'output_index': index,
                    'delta': part}))
        if not any(len(content.get('text', '')) > 100_000 for content in item.get('content', [])):
            frames.append(sse('response.output_item.done', {
                'type': 'response.output_item.done', 'output_index': index, 'item': item}))
    terminal = {'type': 'response.completed', 'response': value}
    frames.append(sse('response.completed', terminal))
    return b''.join(frames)


def glm_stream(value):
    if len(value.get('choices', [])) != 1:
        return sse(None, value) + sse(None, '[DONE]')
    choice = value['choices'][0]
    message = choice['message']
    frames = [sse(None, {'id': 'fixture', 'model': value.get('model', 'fixture'),
                         'choices': [{'index': 0, 'delta': {'role': 'assistant'}, 'finish_reason': None}],
                         'usage': None})]
    if message.get('content'):
        for part in split_text(message['content']) or [message['content']]:
            frames.append(sse(None, {'id': 'fixture', 'model': value.get('model', 'fixture'),
                                     'choices': [{'index': 0, 'delta': {'content': part}, 'finish_reason': None}],
                                     'usage': None}))
    if message.get('reasoning_content'):
        for part in split_text(message['reasoning_content']) or [message['reasoning_content']]:
            frames.append(sse(None, {'id': 'fixture', 'model': value.get('model', 'fixture'),
                                     'choices': [{'index': 0, 'delta': {'reasoning_content': part}, 'finish_reason': None}],
                                     'usage': None}))
    for index, call in enumerate(message.get('tool_calls', [])):
        function = call['function']
        raw = function['arguments'] if isinstance(function['arguments'], str) else json.dumps(function['arguments'])
        parts = split_text(raw) or [raw]
        for part_index, part in enumerate(parts):
            tool = {'index': index, 'function': {'arguments': part}}
            if part_index == 0:
                tool.update({'id': call['id'], 'type': 'function', 'function': {'name': function['name'],
                                                                                   'arguments': part}})
            frames.append(sse(None, {'id': 'fixture', 'model': value.get('model', 'fixture'),
                                     'choices': [{'index': 0, 'delta': {'tool_calls': [tool]}, 'finish_reason': None}],
                                     'usage': None}))
    frames.append(sse(None, {'id': 'fixture', 'model': value.get('model', 'fixture'),
                             'choices': [{'index': 0, 'delta': {}, 'finish_reason': choice['finish_reason']}],
                             'usage': value['usage']}))
    frames.append(sse(None, '[DONE]'))
    return b''.join(frames)


def streamed_body(path, value):
    if path.endswith('/messages'):
        return anthropic_stream(value)
    if path.endswith('/responses'):
        return openai_stream(value)
    if path.endswith('/chat/completions'):
        return glm_stream(value)
    return None


class Fixture(unittest.TestCase):
    execution_args = ['--sandbox', 'bubblewrap']
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix='danso-providers-')
        self.root = Path(self.tmp.name)
        self.repo = self.root / 'repo'
        self.repo.mkdir()
        self.home = self.root / 'home'
        self.home.mkdir()
        self.session = self.root / 'session.jsonl'
        self.requests = []
        self.responses = []
        self.headers = []
        self.paths = []
        self.retry_after = None
        # (name, value) pairs added to every response, repeats allowed.
        self.extra_headers = []
        self.error_body_delay = 0
        self.stream_delay = 0
        # Which requests have begun streaming, by their index in `requests`.
        # A bare shared Event cannot say WHOSE stream started: every handler
        # sets the same object on every chunk, so a test waiting for "my
        # request started" also accepts "some other request started" — which
        # for a cancelled request means a handler that is still winding down.
        self.stream_started = set()
        # When set to an Event, a streamed response is held open after its
        # first frame until the Event fires. A test that cancels mid-stream
        # needs the stream to still be mid-stream when the signal lands;
        # a fixed inter-frame delay only made that likely (#127).
        self.stream_hold = None
        self.fixture_lock = threading.Lock()
        owner = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                payload = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                # Appending and reading the index must be one step: two handlers
                # racing here would both claim the same index.
                with owner.fixture_lock:
                    owner.requests.append(payload)
                    index = len(owner.requests) - 1
                    owner.headers.append(dict(self.headers))
                    owner.paths.append(self.path)
                    status, body = owner.responses.pop(0) if owner.responses else (500, {})
                    hold = owner.stream_hold
                if callable(body):
                    body = body(payload)
                data = body if isinstance(body, bytes) else json.dumps(body).encode()
                stream = (status == 200 and not isinstance(body, bytes)
                          and payload.get('stream') is True
                          and streamed_body(self.path, body))
                if stream:
                    data = stream
                self.send_response(status)
                if status == 302:
                    self.send_header('Location', f'http://127.0.0.1:{owner.server.server_port}/redirected')
                if owner.retry_after is not None:
                    self.send_header('Retry-After', owner.retry_after)
                for name, value in owner.extra_headers:
                    self.send_header(name, value)
                if stream:
                    self.send_header('Content-Type', 'text/event-stream')
                self.send_header('Content-Length', str(len(data)))
                self.end_headers()
                if status != 200:
                    time.sleep(owner.error_body_delay)
                try:
                    if stream and (owner.stream_delay or hold is not None):
                        for position, part in enumerate(p for p in data.split(b'\n\n') if p):
                            self.wfile.write(part + b'\n\n')
                            self.wfile.flush()
                            owner.stream_started.add(index)
                            if position == 0 and hold is not None:
                                hold.wait(10)
                            time.sleep(owner.stream_delay)
                    else:
                        self.wfile.write(data)
                        self.wfile.flush()
                        if stream:
                            owner.stream_started.add(index)
                except (BrokenPipeError, ConnectionResetError):
                    pass

            def log_message(self, *_):
                pass

        self.server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def wait_for_stream(self, index, timeout):
        """Wait until the request at `index` has begun streaming.

        Polling a per-request fact rather than waiting on one shared Event:
        the caller needs to know its OWN request reached the wire, and a signal
        that any request did is not the same claim.
        """
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if index in self.stream_started:
                return True
            time.sleep(0.01)
        return index in self.stream_started

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()
        self.tmp.cleanup()

    def env(self, provider):
        prefix = {'openai': 'OPENAI', 'glm': 'GLM', 'anthropic': 'ANTHROPIC'}[provider]
        key_name = {'openai': 'OPENAI_API_KEY', 'glm': 'ZAI_API_KEY',
                    'anthropic': 'ANTHROPIC_API_KEY'}[provider]
        return {'PATH': '/usr/bin:/bin', 'HOME': str(self.home), key_name: 'synthetic-key',
                f'DANSO_{prefix}_BASE_URL': f'http://127.0.0.1:{self.server.server_port}/api'}

    def streaming_env(self, provider):
        # Opt the runtime into provider SSE ingestion (issue #98 b).
        env = self.env(provider)
        env['DANSO_PROVIDER_STREAM'] = '1'
        return env

    def run_cli(self, provider, *extra, env=None, model='fixture'):
        return subprocess.run([str(BIN), *self.execution_args, '--cwd', str(self.repo), '--session', str(self.session),
                               '--provider', provider, '--model', model, *extra, '-p', 'do task'],
                              capture_output=True, text=True, timeout=15, env=env or self.env(provider))

    def usage(self, p):
        a = [json.loads(l.split('=', 1)[1]) for l in p.stderr.splitlines() if l.startswith('DANSO_USAGE=')]
        b = [json.loads(l.split('=', 1)[1]) for l in p.stderr.splitlines() if l.startswith('PIRI_USAGE=')]
        self.assertEqual(len(a), 1, p.stderr)
        self.assertEqual(a, b)
        return a[0]


class Providers(Fixture):
    def test_sse_delta_order_and_anthropic_transport(self):
        for provider in ('anthropic', 'openai', 'glm'):
            with self.subTest(provider=provider):
                self.session = self.root / f'delta-{provider}.jsonl'
                text = f'{provider}-delta-order'
                self.responses.append((200, response(provider, text=text)))
                p = self.run_cli(provider, '--no-tools', env=self.streaming_env(provider))
                self.assertEqual(p.returncode, 0, p.stderr)
                self.assertTrue(self.requests[-1]['stream'])
                # Live deltas stream as frames; the FinalAnswer render is
                # suppressed so the text is never written twice.
                deltas, tail = [], []
                for line in p.stdout.splitlines():
                    if line.startswith('{"type":"danso_text_delta"'):
                        deltas.append(json.loads(line)['text'])
                    elif line.strip():
                        tail.append(line)
                self.assertTrue(deltas, p.stdout)
                self.assertEqual(''.join(deltas), text)
                # FinalAnswer render is suppressed: the frames carried the text.
                self.assertEqual(tail, [])
                self.assertEqual(
                    self.paths[-1],
                    {'anthropic': '/api/v1/messages', 'openai': '/api/responses',
                     'glm': '/api/chat/completions'}[provider],
                )

    def test_incomplete_sse_fails_closed_without_journaling_or_replay(self):
        partial = {
            'anthropic': b'event: message_start\ndata: {"type":"message_start"}\n\n',
            'openai': b'event: response.created\ndata: {"type":"response.created"}\n\n',
            'glm': b'data: {"choices":[],"usage":null}\n\n',
        }
        for provider, body in partial.items():
            with self.subTest(provider=provider):
                self.session = self.root / f'incomplete-{provider}.jsonl'
                before_requests = len(self.requests)
                self.responses.append((200, body))
                p = self.run_cli(provider, '--provider-retries', '3', '--no-tools',
                                 env=self.streaming_env(provider))
                self.assertEqual(p.returncode, 3, p.stderr)
                self.assertNotIn('"role":"assistant"', self.session.read_text())
                self.assertEqual(len(self.requests), before_requests + 1)

    def test_sse_stream_past_the_transfer_cap_still_completes(self):
        """SSE framing multiplies transfer bytes (#180): one JSON frame per
        delta means a turn inside the output-token contract can transfer
        well past 1 MiB. The streamed turn must complete, not fail as
        `response_too_large`."""
        for provider in ('anthropic', 'glm'):
            with self.subTest(provider=provider):
                self.session = self.root / f'big-stream-{provider}.jsonl'
                text = 'x' * 1_500_000
                self.responses.append((200, response(provider, text=text, reasoning=False)))
                p = self.run_cli(provider, '--no-tools', env=self.streaming_env(provider))
                self.assertEqual(p.returncode, 0, p.stderr)
                self.assertNotIn('DANSO_PROVIDER=', p.stderr)
                deltas = [json.loads(line)['text'] for line in p.stdout.splitlines()
                          if line.startswith('{"type":"danso_text_delta"')]
                self.assertEqual(''.join(deltas), text)

    def test_sse_stream_over_the_streaming_bound_fails_closed(self):
        """Past the streaming transfer bound (#180) the turn still fails as
        `response_too_large`, and the stderr diagnostic names our own
        counters — the bound, accumulated bytes, frames — never the body."""
        self.session = self.root / 'overbound-stream.jsonl'
        self.responses.append((200, response('glm', text='x' * (17 * 1024 * 1024),
                                             reasoning=False)))
        p = self.run_cli('glm', '--no-tools', env=self.streaming_env('glm'))
        self.assertEqual(p.returncode, 3, p.stderr)
        self.assertIn('response_too_large', p.stderr)
        self.assertIn('transfer bound', p.stderr)
        self.assertIn('frames', p.stderr)
        self.assertNotIn('xxxxx', p.stderr)

    def test_stream_wait_is_bound_to_one_request(self):
        """A signal for another request must not satisfy this one's wait.

        The cancellation test terminates the process as soon as its wait
        returns, and both of its assertions assume that run reached the wire.
        A wait that a *different* request can satisfy therefore cancels a run
        that may not have sent anything yet — leaving no request to count, and
        possibly arriving before the signal handler is installed. This pins the
        property rather than the timing, which is what a shared Event lost.
        """
        self.stream_started.clear()
        threading.Timer(0.02, lambda: self.stream_started.add(6)).start()
        self.assertFalse(self.wait_for_stream(7, 0.3),
                         'request 6 starting must not satisfy a wait for request 7')
        self.stream_started.add(7)
        self.assertTrue(self.wait_for_stream(7, 0.3))

    def test_mid_stream_cancellation_does_not_retry_or_journal_partial_response(self):
        for provider in ('anthropic', 'openai', 'glm'):
            with self.subTest(provider=provider):
                self.session = self.root / f'cancel-{provider}.jsonl'
                before_requests = len(self.requests)
                self.responses.append((200, response(provider, text='cancel-after-first-delta')))
                # Hold the stream open after its first frame. Waiting for the
                # stream to start and then racing SIGTERM against the remaining
                # frames left a ~0.4s window on a loaded runner in which the
                # run completed first (#127). Held, it cannot complete until
                # the test lets it.
                self.stream_hold = threading.Event()
                command = [str(BIN), *self.execution_args, '--cwd', str(self.repo), '--session', str(self.session),
                           '--provider', provider, '--model', 'fixture', '--provider-retries', '3', '--no-tools',
                           '-p', 'do task']
                process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                           text=True, env=self.streaming_env(provider))
                try:
                    # Wait for THIS request's stream, not for any stream. The
                    # assertions below depend on this run having got as far as
                    # sending its request and receiving a delta; cancelling
                    # before that leaves no request to count and can arrive
                    # before the signal handler is installed.
                    self.assertTrue(self.wait_for_stream(before_requests, 5),
                                    'fixture did not start the SSE response for this request')
                    process.terminate()
                    stdout, stderr = process.communicate(timeout=5)
                finally:
                    self.stream_hold.set()
                    self.stream_hold = None
                    if process.poll() is None:
                        process.kill()
                        process.communicate()
                self.assertEqual(process.returncode, 143, stderr)
                # Any cancelled text may only ever appear inside a live
                # delta frame — never as final output or a journal entry.
                for line in stdout.splitlines():
                    if 'cancel-after-first-delta' in line:
                        self.assertIn('danso_text_delta', line)
                self.assertNotIn('"role":"assistant"', self.session.read_text())
                self.assertEqual(len(self.requests), before_requests + 1)

    def test_anthropic_tool_stream_is_only_committed_after_completion(self):
        self.responses.extend([(200, response('anthropic', [('write', {'path': 'anthropic-streamed', 'content': 'ok'})])),
                               (200, response('anthropic', text='done-after-tool'))])
        p = self.run_cli('anthropic')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual((self.repo / 'anthropic-streamed').read_text(), 'ok')
        self.assertEqual(p.stdout.strip(), 'done-after-tool')

    def test_no_tools_rejects_unsolicited_side_effect_and_remains_resumable(self):
        self.responses.append((200, response('openai', actions=[('bash', {'command':'touch forbidden'})])))
        failed = self.run_cli('openai', '--no-tools')
        self.assertNotEqual(failed.returncode, 0)
        self.assertFalse((self.repo / 'forbidden').exists())
        self.assertEqual(self.requests[0]['tools'], [])
        self.assertNotIn('toolCall', self.session.read_text())
        self.responses.append((200, response('openai', text='EXTRACTED')))
        success = self.run_cli('openai', '--no-tools')
        self.assertEqual(success.returncode, 0, success.stderr)
        self.assertEqual(success.stdout.strip(), 'EXTRACTED')
        self.assertEqual(self.requests[1]['tools'], [])

    def test_roundtrip_resume_reasoning_auth_usage_and_sandbox(self):
        for provider in ('openai', 'glm'):
            with self.subTest(provider=provider):
                self.session = self.root / f'{provider}.jsonl'
                self.requests.clear()
                self.responses.extend([(200, response(provider, [
                    ('write', {'path': 'hello.txt', 'content': 'hello'}),
                    ('read', {'path': 'hello.txt'}),
                    ('edit', {'path': 'hello.txt', 'oldText': 'hello', 'newText': 'world'}),
                    ('bash', {'command': 'test -z "${OPENAI_API_KEY:-}${ZAI_API_KEY:-}" && cat hello.txt'})])),
                    (200, response(provider))])
                p = self.run_cli(provider, '--reasoning-effort', 'max')
                self.assertEqual(p.returncode, 0, p.stderr)
                self.assertEqual((self.repo / 'hello.txt').read_text(), 'world')
                results = [e['message'] for e in map(json.loads, self.session.read_text().splitlines())
                           if e.get('message', {}).get('role') == 'toolResult']
                self.assertEqual(len(results), 4)
                self.assertTrue(all(not r['isError'] for r in results))
                usage = self.usage(p)
                self.assertEqual((usage['requests'], usage['inputTokens'], usage['cacheReadTokens'], usage['totalTokens']), (2, 16, 4, 30))
                self.assertEqual(usage['models'], [f'{provider}/fixture'])
                self.assertEqual({k.lower(): v for k, v in self.headers[-1].items()}['authorization'], 'Bearer synthetic-key')
                self.assertNotIn('x-api-key', {k.lower() for k in self.headers[-1]})
                self.assertEqual(self.paths[-1], '/api/responses' if provider == 'openai' else '/api/chat/completions')
                self.assertEqual(len(self.requests[0]['tools']), 4)
                if provider == 'openai':
                    self.assertFalse(self.requests[0]['store'])
                    self.assertEqual(self.requests[0]['reasoning'], {'effort': 'max'})
                    self.assertIn('reasoning.encrypted_content', self.requests[0]['include'])
                    self.assertIn('opaque-fixture', json.dumps(self.requests[1]['input']))
                    outputs = [i for i in self.requests[1]['input'] if i.get('type') == 'function_call_output']
                    self.assertEqual([i['call_id'] for i in outputs], ['call0', 'call1', 'call2', 'call3'])
                else:
                    self.assertEqual(self.requests[0]['thinking'], {'type': 'enabled', 'clear_thinking': False})
                    self.assertEqual(self.requests[0]['reasoning_effort'], 'max')
                    self.assertIn('fixture-reasoning', json.dumps(self.requests[1]['messages']))
                    outputs = [i for i in self.requests[1]['messages'] if i['role'] == 'tool']
                    self.assertEqual([i['tool_call_id'] for i in outputs], ['call0', 'call1', 'call2', 'call3'])
                before = self.session.read_bytes()
                (self.repo / 'hello.txt').write_text('resume sentinel')
                self.responses.append((200, response(provider, text='resumed')))
                p = self.run_cli(provider)
                self.assertEqual(p.returncode, 0, p.stderr)
                self.assertEqual(p.stdout, 'resumed\n')
                self.assertEqual(self.usage(p)['requests'], 1)
                self.assertTrue(self.session.read_bytes().startswith(before))
                self.assertEqual((self.repo / 'hello.txt').read_text(), 'resume sentinel')
                self.assertNotIn('synthetic-key', self.session.read_text() + p.stderr + p.stdout)

    def test_invalid_responses_never_execute_partial_batch(self):
        for provider in ('openai', 'glm'):
            base = response(provider, [('write', {'path': 'must-not-exist', 'content': 'bad'})])
            variants = []
            if provider == 'openai':
                for status in ('incomplete', 'failed', 'in_progress'):
                    r = copy.deepcopy(base); r['status'] = status; variants.append(r)
                r = copy.deepcopy(base); r['output'].append({'type': 'unknown'}); variants.append(r)
                r = copy.deepcopy(base); r['output'][-1]['arguments'] = '{'; variants.append(r)
                r = copy.deepcopy(base); r['output'][0].pop('encrypted_content'); variants.append(r)
                r = copy.deepcopy(base); r['output'].append(r['output'][-1]); variants.append(r)
                r = copy.deepcopy(base); r['output'][-1]['call_id'] = ''; variants.append(r)
            else:
                for reason in ('length', 'sensitive', 'network_error', 'stop'):
                    r = copy.deepcopy(base); r['choices'][0]['finish_reason'] = reason; variants.append(r)
                r = copy.deepcopy(base); r['choices'][0]['message']['tool_calls'][0]['function']['arguments'] = '[]'; variants.append(r)
                r = copy.deepcopy(base); r['choices'][0]['message']['tool_calls'] *= 2; variants.append(r)
                r = copy.deepcopy(base); r['choices'] *= 2; variants.append(r)
            for i, r in enumerate(variants):
                with self.subTest(provider=provider, variant=i):
                    self.session = self.root / f'bad-{provider}-{i}.jsonl'
                    self.responses.append((200, r))
                    p = self.run_cli(provider)
                    self.assertEqual(p.returncode, 3, p.stderr)
                    self.assertFalse((self.repo / 'must-not-exist').exists())

    def test_http_errors_bounds_and_no_redirect_or_retry(self):
        for provider in ('openai', 'glm'):
            for status, body in ((429, b'SENSITIVE_BODY'), (302, b'SENSITIVE_BODY'), (200, b'{' + b'x' * (1024 * 1024)), (200, b'not json')):
                with self.subTest(provider=provider, status=status, size=len(body)):
                    self.session = self.root / f'http-{len(self.requests)}.jsonl'
                    count = len(self.requests)
                    self.responses.append((status, body))
                    p = self.run_cli(provider, '--provider-retries', '0')
                    self.assertEqual(p.returncode, 3, p.stderr)
                    self.assertEqual(len(self.requests), count + 1)
                    self.assertNotIn('SENSITIVE_BODY', p.stderr)
                    self.assertNotIn('synthetic-key', p.stderr)
                    self.assertEqual(self.usage(p)['requests'], 0)

    def test_config_and_history_errors_before_dispatch(self):
        for provider in ('openai', 'glm'):
            env = self.env(provider)
            base_var = next(k for k in env if k.endswith('BASE_URL'))
            for i, url in enumerate(('http://example.com', 'https://user:secret@example.com',
                                     'https://example.com?key=secret', 'https://example.com#secret')):
                self.session = self.root / f'config-{provider}-{i}.jsonl'
                env[base_var] = url
                p = self.run_cli(provider, env=env)
                self.assertEqual(p.returncode, 2, p.stderr)
                self.assertNotIn('secret', p.stderr)
            self.assertEqual(len(self.requests), 0)
            self.session = self.root / f'history-{provider}.jsonl'
            self.responses.append((200, response(provider)))
            p = self.run_cli(provider)
            self.assertEqual(p.returncode, 0, p.stderr)
            entries = list(map(json.loads, self.session.read_text().splitlines()))
            entries[-1]['message']['content'] = [{'type': 'image'}]
            self.session.write_text(''.join(json.dumps(e) + '\n' for e in entries))
            count = len(self.requests)
            p = self.run_cli(provider)
            self.assertEqual(p.returncode, 2, p.stderr)
            self.assertEqual(len(self.requests), count)
            # Clear captures before next provider's config checks.
            self.requests.clear()

    def test_derived_request_budget_and_unresolved_recovery_before_dispatch(self):
        for provider in ('openai', 'glm'):
            self.session = self.root / f'large-{provider}.jsonl'
            model = 'gpt-5.6-luna' if provider == 'openai' else 'glm-5.3-flash'
            size = 530 * 1024 if provider == 'openai' else 480 * 1024
            self.responses.extend([
                (200, response(provider, text='x' * size)),
                (200, response(provider, text='within derived budget')),
            ])
            p = self.run_cli(provider, model=model)
            self.assertEqual(p.returncode, 0, p.stderr)
            count = len(self.requests)
            p = self.run_cli(provider, model=model)
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertEqual(len(self.requests), count + 1)
            if provider == 'openai':
                self.assertGreater(
                    len(json.dumps(self.requests[-1], separators=(',', ':')).encode()),
                    512 * 1024,
                )
            self.session = self.root / f'unresolved-{provider}.jsonl'
            self.responses.append((200, response(provider)))
            p = self.run_cli(provider)
            self.assertEqual(p.returncode, 0, p.stderr)
            entries = list(map(json.loads, self.session.read_text().splitlines()))
            entries[-1]['message']['content'] = [{'type': 'toolCall', 'id': 'orphan',
                                                  'name': 'write', 'arguments': {'path': 'x', 'content': 'x'}}]
            self.session.write_text(''.join(json.dumps(e) + '\n' for e in entries))
            count = len(self.requests)
            p = self.run_cli(provider)
            self.assertEqual(p.returncode, 2, p.stderr)
            self.assertIn('unresolved tool operation', p.stderr)
            self.assertEqual(len(self.requests), count)

    def test_aggregate_usage_overflow_is_normal_failure(self):
        for provider in ('openai', 'glm'):
            for extra in (1, 2):
                with self.subTest(provider=provider, extra=extra):
                    self.session = self.root / f'overflow-{provider}-{extra}.jsonl'
                    first = response(provider, [('read', {'path': 'hello'})])
                    second = response(provider)
                    key_in, key_out, details = (('input_tokens', 'output_tokens', 'input_tokens_details')
                                               if provider == 'openai' else
                                               ('prompt_tokens', 'completion_tokens', 'prompt_tokens_details'))
                    first['usage'] = {key_in: 2**64 - 2, key_out: 1, details: {'cached_tokens': 0}}
                    second['usage'] = {key_in: extra, key_out: 0, details: {'cached_tokens': 0}}
                    (self.repo / 'hello').write_text('hello')
                    self.responses.extend([(200, first), (200, second)])
                    p = self.run_cli(provider)
                    self.assertEqual(p.returncode, 3, p.stderr)
                    self.assertIn('usage overflow', p.stderr)
                    self.assertNotIn('panicked', p.stderr)
                    usage = self.usage(p)
                    self.assertEqual(usage['requests'], 1)
                    self.assertEqual(usage['totalTokens'], 2**64 - 1)

    def test_glm_accepts_documented_object_arguments(self):
        r = response('glm', [('write', {'path': 'object-args', 'content': 'ok'})])
        r['choices'][0]['message']['tool_calls'][0]['function']['arguments'] = {'path': 'object-args', 'content': 'ok'}
        self.responses.extend([(200, r), (200, response('glm'))])
        p = self.run_cli('glm')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual((self.repo / 'object-args').read_text(), 'ok')

    def test_output_token_cap_maps_per_provider_flag_and_env(self):
        # Default 16384 (issue #69 A).
        self.responses.append((200, response('glm')))
        p = self.run_cli('glm')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.requests[0]['max_tokens'], 16384)
        # Explicit flag maps to GLM max_tokens.
        self.responses.append((200, response('glm')))
        p = self.run_cli('glm', '--max-output-tokens', '8192')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.requests[1]['max_tokens'], 8192)
        # OpenAI maps the same flag to max_output_tokens.
        self.responses.append((200, response('openai')))
        p = self.run_cli('openai', '--max-output-tokens', '2048')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.requests[2]['max_output_tokens'], 2048)
        # Environment default, flag precedence, and fail-closed range.
        env = self.env('glm')
        env['DANSO_MAX_OUTPUT_TOKENS'] = '4096'
        self.responses.append((200, response('glm')))
        p = self.run_cli('glm', env=env)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.requests[3]['max_tokens'], 4096)
        env['DANSO_MAX_OUTPUT_TOKENS'] = 'not-a-number'
        p = self.run_cli('glm', env=env)
        self.assertEqual(p.returncode, 2, p.stderr)
        self.assertIn('configuration', p.stderr)
        p = self.run_cli('glm', '--max-output-tokens', '128')
        self.assertEqual(p.returncode, 2, p.stderr)
        self.assertIn('configuration', p.stderr)

    def test_zai_slow_error_body_retains_http_and_header(self):
        self.error_body_delay = 2
        self.retry_after = '120'
        self.responses.append((429, {'error': {'code': '1305', 'message': 'SENSITIVE_BODY'}}))
        started = time.monotonic()
        p = self.run_cli('glm', '--provider-retries', '0')
        self.assertLess(time.monotonic() - started, 1.9)
        self.assertEqual(p.returncode, 3, p.stderr)
        self.assertNotIn('SENSITIVE_BODY', p.stderr)
        records = [json.loads(line.split('=', 1)[1]) for line in p.stderr.splitlines() if line.startswith('DANSO_HTTP=')]
        self.assertEqual(records, [{'version': 1, 'provider': 'zai', 'http_status': 429,
                                    'provider_code': None, 'retry_after_seconds': 120}])

    def test_zai_error_metadata_is_optional_bounded_and_body_free(self):
        self.retry_after = '120'
        for provider, body, expected in (
            ('glm', {'error': {'code': '1305', 'message': 'SENSITIVE_BODY'}}, 1305),
            ('glm', {'error': {'code': 1302, 'message': 'SENSITIVE_BODY'}}, 1302),
            ('glm', b'{"error":{"code":1302,"code":1305}}', None),
            ('glm', b'SENSITIVE_BODY' * 2000, None),
            ('openai', {'error': {'code': '1305'}}, None),
        ):
            with self.subTest(provider=provider, expected=expected):
                self.responses.append((429, body))
                p = self.run_cli(provider, '--provider-retries', '0')
                self.assertEqual(p.returncode, 3, p.stderr)
                self.assertNotIn('SENSITIVE_BODY', p.stderr)
                records = [line for line in p.stderr.splitlines() if line.startswith('DANSO_HTTP=')]
                if provider == 'openai':
                    self.assertEqual(records, [])
                else:
                    self.assertEqual(len(records), 1)
                    self.assertEqual(json.loads(records[0].split('=', 1)[1]), {
                        'version': 1, 'provider': 'zai', 'http_status': 429,
                        'provider_code': expected, 'retry_after_seconds': 120})
                self.assertIn('"http_status":429', p.stderr)

    def test_zai_quota_exhaustion_429_fails_closed_without_retry_burn(self):
        """Official Z.AI table (#180 part 2): a quota/subscription 429 —
        1113, 1308..=1311, 1313..=1321, including the observed 1310
        weekly/monthly exhaustion — resets in hours or days, so the bounded
        retry schedule cannot recover. The first response fails the turn
        with the diagnostic attached; transient 429s (1302) keep the
        schedule."""
        for code in ('1113', '1308', '1309', '1310', '1311', '1313', '1316', '1321'):
            with self.subTest(code=code):
                before = len(self.requests)
                self.responses.append((429, {'error': {'code': code, 'message': 'SENSITIVE_BODY'}}))
                p = self.run_cli('glm', '--provider-retries', '3')
                self.assertEqual(p.returncode, 3, p.stderr)
                self.assertNotIn('SENSITIVE_BODY', p.stderr)
                self.assertEqual(len(self.requests), before + 1, code)
                records = [json.loads(line.split('=', 1)[1]) for line in p.stderr.splitlines()
                           if line.startswith('DANSO_HTTP=')]
                self.assertEqual(records, [{'version': 1, 'provider': 'zai', 'http_status': 429,
                                            'provider_code': int(code), 'retry_after_seconds': None}])
        # The same exhaustion fast-fails on the SSE ingestion path.
        before = len(self.requests)
        self.responses.append((429, {'error': {'code': '1310', 'message': 'SENSITIVE_BODY'}}))
        p = self.run_cli('glm', '--provider-retries', '3', env=self.streaming_env('glm'))
        self.assertEqual(p.returncode, 3, p.stderr)
        self.assertEqual(len(self.requests), before + 1)
        # Transient rate limiting keeps the schedule: one retry, two requests.
        self.retry_after = '1'
        for _ in range(2):
            self.responses.append((429, {'error': {'code': '1302', 'message': 'SENSITIVE_BODY'}}))
        p = self.run_cli('glm', '--provider-retries', '1')
        self.assertEqual(p.returncode, 3, p.stderr)
        self.assertEqual(len(self.requests), before + 3)

    def test_glm_compatible_limit_headers_classify_429_beside_pinned_http_record(self):
        """#252: an OpenAI-compatible GLM host (Venice) answers 429 with a
        prose-only body, so only its numeric x-ratelimit-* headers can tell
        our key's limit from provider overload. The pinned DANSO_HTTP v1
        record is unchanged; DANSO_HTTP_LIMITS carries the allowlisted
        integers and the scope. No prose, request id or other header prints."""
        overloaded = {'error': 'The model is currently overloaded. Please try again later.',
                      'venice_request_id': 'SENSITIVE_ID'}
        roomy = [('x-ratelimit-remaining-requests', '195'),
                 ('x-ratelimit-remaining-tokens', '3900000'),
                 ('x-ratelimit-reset-requests', '1797470497865'),
                 ('x-ratelimit-remaining', '48'),
                 ('x-ratelimit-limit-requests', '200'),
                 ('x-venice-secret', 'SENSITIVE_HEADER')]
        cases = (
            (429, roomy, 'provider', 195, 3900000, 1797470497865, 48),
            (429, [('x-ratelimit-remaining-requests', '0'),
                   ('x-ratelimit-remaining-tokens', '3900000')], 'key', 0, 3900000, None, None),
            (429, [('x-ratelimit-remaining', '0')], 'key', None, None, None, 0),
            # Non-integer and repeated values are dropped, never echoed.
            (429, [('x-ratelimit-remaining-requests', 'SENSITIVE_HEADER'),
                   ('x-ratelimit-remaining-tokens', '7'),
                   ('x-ratelimit-remaining-tokens', '0')], 'unknown', None, None, None, None),
            (429, [], 'unknown', None, None, None, None),
            # Only a 429 is classified; a 503 keeps the headers alone.
            (503, roomy, None, 195, 3900000, 1797470497865, 48),
        )
        self.retry_after = '30'
        for status, headers, scope, requests, tokens, reset, budget in cases:
            with self.subTest(status=status, scope=scope, headers=headers):
                self.extra_headers = headers
                self.responses.append((status, overloaded))
                p = self.run_cli('glm', '--provider-retries', '0')
                self.assertEqual(p.returncode, 3, p.stderr)
                for marker in ('SENSITIVE_ID', 'SENSITIVE_HEADER', 'overloaded'):
                    self.assertNotIn(marker, p.stderr)
                http = [json.loads(line.split('=', 1)[1]) for line in p.stderr.splitlines()
                        if line.startswith('DANSO_HTTP=')]
                self.assertEqual(http, [{'version': 1, 'provider': 'zai', 'http_status': status,
                                         'provider_code': None, 'retry_after_seconds': 30}])
                limits = [json.loads(line.split('=', 1)[1]) for line in p.stderr.splitlines()
                          if line.startswith('DANSO_HTTP_LIMITS=')]
                self.assertEqual(limits, [{'version': 1, 'provider': 'glm-compatible',
                                           'http_status': status, 'rate_limit_scope': scope,
                                           'remaining_requests': requests, 'remaining_tokens': tokens,
                                           'reset_requests': reset, 'remaining_error_budget': budget}])
        # The SSE ingestion path attaches the same records.
        self.extra_headers = roomy
        self.responses.append((429, overloaded))
        p = self.run_cli('glm', '--provider-retries', '0', env=self.streaming_env('glm'))
        self.assertEqual(p.returncode, 3, p.stderr)
        limits = [json.loads(line.split('=', 1)[1]) for line in p.stderr.splitlines()
                  if line.startswith('DANSO_HTTP_LIMITS=')]
        self.assertEqual([r['rate_limit_scope'] for r in limits], ['provider'])
        # Other providers never emit either record.
        self.responses.append((429, overloaded))
        p = self.run_cli('openai', '--provider-retries', '0')
        self.assertEqual(p.returncode, 3, p.stderr)
        self.assertNotIn('DANSO_HTTP', p.stderr)

    def test_glm_thinking_toggle_length_diagnosis_and_endpoint_conflicts(self):
        # Default body keeps thinking enabled (issue #70 A).
        self.responses.append((200, response('glm')))
        p = self.run_cli('glm')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.requests[-1]['thinking'], {'type': 'enabled', 'clear_thinking': False})
        # --glm-thinking disabled reaches the wire body.
        self.responses.append((200, response('glm')))
        p = self.run_cli('glm', '--glm-thinking', 'disabled')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(self.requests[-1]['thinking'], {'type': 'disabled', 'clear_thinking': False})
        # A terminal `length` finish maps onto the shared max_tokens diagnosis
        # (issue #70 A + #69 B).
        truncated = response('glm')
        truncated['choices'][0]['finish_reason'] = 'length'
        self.responses.append((200, truncated))
        p = self.run_cli('glm')
        self.assertEqual(p.returncode, 3, p.stderr)
        records = [l for l in p.stderr.splitlines() if l.startswith('DANSO_PROVIDER=')]
        self.assertEqual(len(records), 1, p.stderr)
        record = json.loads(records[0].split('=', 1)[1])
        self.assertEqual(record['reason'], 'max_tokens')
        self.assertEqual(record['output_tokens_max'], 16384)
        # Unknown presets and preset/base conflicts fail closed (issue #70 B).
        self.responses.append((200, response('glm')))
        p = self.run_cli('glm', '--glm-endpoint', 'staging')
        self.assertEqual(p.returncode, 2, p.stderr)
        p = self.run_cli('glm', '--glm-endpoint', 'coding')
        self.assertEqual(p.returncode, 2, p.stderr)
        self.assertIn('conflicts', p.stderr)

    def test_openai_saved_output_cannot_disagree_with_history(self):
        self.responses.append((200, response('openai')))
        p = self.run_cli('openai')
        self.assertEqual(p.returncode, 0, p.stderr)
        entries = list(map(json.loads, self.session.read_text().splitlines()))
        entries[-1]['message']['dansoOpenAIOutput'][-1]['content'][0]['text'] = 'tampered'
        self.session.write_text(''.join(json.dumps(e) + '\n' for e in entries))
        p = self.run_cli('openai')
        self.assertEqual(p.returncode, 2, p.stderr)
        self.assertEqual(len(self.requests), 1)


if __name__ == '__main__':
    unittest.main(verbosity=2)
