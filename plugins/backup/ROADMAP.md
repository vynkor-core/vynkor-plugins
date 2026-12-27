# Recovery boundaries

- Live restore is excluded because overwriting open databases can corrupt data. Recovery requires stopping Vynkor and checking the source mapping by hand.
- Automatic link recreation is excluded because a target can point outside the recovery tree.
- Encryption and remote replication need a separate key recovery and storage policy. Use a protected second disk today.
- A simultaneous snapshot across databases and ordinary files would require coordinated quiescing of their writers.
