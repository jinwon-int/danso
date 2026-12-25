# MCP tools

`--mcp-config <absolute path>` lets a run use tools of external
[MCP](https://modelcontextprotocol.io) servers over stdio (issue #260). Without
the flag nothing changes: the four builtin tools and every request stay as they
were.

## Configuration

The file uses the common `mcpServers` shape:

```json
{
  "mcpServers": {
    "web": {
      "command": "node",
      "args": ["/usr/lib/node_modules/example-mcp/dist/index.js"],
      "env": {"EXAMPLE_API_KEY": "..."},
      "description": "web pages and search",
      "deny": ["expensive_tool"],
      "timeout_seconds": 120
    }
  }
}
```

| Key | Meaning |
| --- | --- |
| `command`, `args`, `env` | How to start the server. `type` may be given and must be `stdio` |
| `description` | One line the model sees beside the server name |
| `allow` | Only these tools can be seen and called; omitted means all |
| `deny` | Tools withheld even when allowed |
| `timeout_seconds` | Wall time of one lookup or call including server start (1..900, default 120). `--tool-timeout-seconds` still applies |

The file must be mode 0600, owned by the current user, free of symlinks,
outside the workspace and at most 32 KiB. Any problem stops the run before a
provider request; the error names a position, never a value.

## What the model gets

- `mcp_describe {server, tool?}` lists a server's tools, or shows one tool's
  description and input schema.
- `mcp_call {server, tool, arguments}` runs one tool.

Schemas are looked up on demand because servers can carry dozens of them and
tool definitions are part of every request.

## Execution

A call runs in the ordinary tool worker: it is journaled `started`/`settled`,
bounded in time and output, and cancelled with its descendants. The server is
started for that call and stopped after it, so servers that keep state between
calls are not supported. Nothing is retried. After a timeout the remote effect
is unknown and the model is told so.

Text results over 48 KiB are cut with a marker. Images and other binary content
are replaced by a short note.

Not supported: HTTP transports, resources, prompts, sampling, and
`--sandbox bubblewrap`, whose workers have no network (the combination is
refused).

## Credentials

The server configuration reaches the worker over stdin, never argv, and a
worker receives credentials of the called server only. Values of `env` entries
whose name contains `KEY`, `TOKEN`, `SECRET`, `PASS`, `AUTH` or `COOKIE` are
masked in tool output. This is not isolation: on the host backend `bash` runs
as the same user and can read the file.
