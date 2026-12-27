# Scope

Access to rootful Docker is equivalent to root on the machine. Keep run, exec, build and pull out of the assistant to avoid introducing or executing arbitrary code. Leave rm and prune to an operator who can verify backups and decide which data to discard.

Keep logs and stats bounded to a single request. Streaming would need cancellation and a separate delivery mechanism. Verify CLI formatting across Docker and Podman versions, especially health and Compose labels. Engines that omit build cache from their disk summary cannot provide a separate figure here.
