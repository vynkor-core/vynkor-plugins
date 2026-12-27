# Scope

- The client supports tools only. Sampling, roots and elicitation would expose additional user data or require an interactive consent flow, so the client declines them.
- Streamable HTTP reads JSON or completed SSE responses. Persistent event streams and live bidirectional requests on an open stream need incremental delivery from the network plugin. On idle expiry the client requests termination for HTTP sessions with an ID. Servers may decline it.
- Trust changes stay in operator-managed files. A chat action for approval would let tool output influence the trust boundary.
