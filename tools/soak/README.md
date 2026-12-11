# fleetly soak test

Stdlib-only load generator that starts `fleetly serve` on loopback, drives the real HTTP API
(register, heartbeat, long-poll claim, send with attachments, replies, captured reports, release,
abandoned claims, rebind, bogus tokens, abrupt disconnects mid long-poll), samples the server every 60 s,
then SIGTERMs it and restarts it once to check state.

    cargo build --release
    python3 tools/soak/soak.py target/release/fleetly /tmp/soak-data tools/soak/samples.csv 46 17871

Args: binary, empty data dir, output CSV, minutes, port. Needs `ps` and `lsof` (macOS).
`run-output.txt` and `samples.csv` are the results of the last run. Clean up the data dir yourself.
Not exercised: expiry/retention (TTL and retention are whole days in config; sweep/checkpoint intervals are not configurable).
