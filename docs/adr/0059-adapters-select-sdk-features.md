# 0059. Let each adapter select the SDK capabilities it uses

## Context

[ADR 0058](0058-provider-and-store-boundaries.md) made the bundled editors,
model adapters and clients optional in the SDK. Cargo combines features
requested for the same normal dependency. A program using the SDK without
defaults and serving its own `TaskHost` still received every SDK default
through each of `basis-a2a`, `basis-tasks` and `basis-host`. Removing the
server's direct request alone left the other two paths intact.

Durable tasks use the host kit's approval policy. Only its configured
session source accepts per-session MCP servers and maintains a workspace
pool with an A2A watch. Accepting an incoming A2A hop requires the shared
metadata key and deadline rules. Calling another agent requires a client.

## Decision

Workspace dependencies on the SDK, host kit and task layer start with
defaults disabled. The CLI and ACP adapter select their existing full
capabilities. The SDK's own defaults stay intact.

- In `basis-host`, approval policy, session control and timestamps work
  without a configured source. `configured-source` enables the session
  source contract, workspace discovery and runtime pool with their model
  and client bindings. The standalone host kit keeps its previous defaults.
- `basis-tasks` imports the host policy without the pool. It enables
  `http-providers` because a recorded workspace task constructs its model
  from endpoint settings. Its standalone defaults also enable
  `builtin-files`, `mcp` and `a2a-client`, each selectable independently.
- `basis-a2a` keeps both workspace tasks and hosted tasks available. Its
  default build requests none of the three optional task bindings. Forward
  each by name. Keep inbound hop handling independent of outbound discovery.
  The CLI explicitly selects all three for its server.

## Consequences

Applications using the A2A server's bundled tools, MCP discovery or
outgoing A2A delegation must request those features when upgrading.
A host supplying its own tasks can use the server with a plain dependency.
The workspace backend still brings model HTTP support. Other dependencies
can independently enable the same SDK or Mentra features.

Check the server's normal and build dependencies in isolation. Testing
the entire workspace also builds the CLI, which can mask a missing
declaration or restore a dependency the isolated server should omit.
