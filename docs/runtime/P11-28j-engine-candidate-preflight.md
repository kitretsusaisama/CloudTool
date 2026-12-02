# P11.28j — Engine-specific remote candidate syntax preflight

## Purpose

P11.28j adds a read-only engine preflight step between candidate construction
and any future remote prepare operation. It provides evidence that the exact
candidate can be parsed by the selected proxy engine, while explicitly not
claiming that a proxy-side effect was prepared or committed.

## Shared evidence contract

`RemoteProxyCandidatePreflightPort` is implemented by the Caddy and Nginx
adapters. Returned `RemoteProxyCandidatePreflight` is bound to:

- operation UUID and canonical `RemoteProxyTransaction::request_sha256()`;
- exact engine and engine-specific preflight method;
- server, app, deployment, hostname and deployment fence;
- candidate digest and observed active-config digest;
- validation timestamp and schema version.

`validate_for` rejects identity, engine, method or digest substitution. This
object is not a `RemoteProxyReceipt`, is not persisted as a prepared receipt,
It is not a `RemoteProxyReceipt`, and it cannot be consumed as evidence for
`Commit` or public traffic promotion.

## Caddy path

1. Validate the transaction and selected engine.
2. Re-attest the process owning the configured loopback admin socket and its
   minimum supported version.
3. Re-read the remote identity material and check the client-key fingerprint
   against the candidate.
4. Fetch the complete Caddy `/config/` JSON and construct a deep clone with the
   candidate route inserted first into `apps.http.servers.srv0.routes`.
5. Fail closed on an absent/non-array route table, a duplicate candidate ID,
   unknown host matcher shapes, unparsed host selectors, or exact/wildcard host
   conflicts. Existing routes remain byte-semantically preserved in order.
6. Write the complete proposed JSON to an exclusive private mode-0600 file
   under the protected identity root, bounded to 16 MiB, then `fsync` it.
7. Run `validate --config <path> --adapter json` through the exact executable
   `/proc/<pid>/exe` identified as owner of the admin socket; clear inherited
   environment, bound execution to ten seconds and kill on timeout.
8. Remove the staging file, re-read and hash the live config, re-attest the
   Caddy process/socket, and reject if either changed during validation.

Caddy validation parses the full JSON config returned by its admin endpoint.
The method does not POST/PATCH to the admin API and does not alter live state.

## Nginx path

1. Validate the transaction, engine and installed CA/client certificate/key
   fingerprints.
2. Require the current Sovereign `vhosts.conf` and hold the existing
   cross-process mutation lock throughout preflight.
3. Verify the exact file generation against the loopback active-generation
   worker probe (production composition also checks the listener process
   executable/inode through the existing verifier).
4. Reject collisions with the current Sovereign-managed exact/wildcard host
   records.
5. Wrap the generated, bounded ASCII `http`-context snippet in a standalone
   `worker_processes/events/http` test configuration.
6. Write an exclusive private same-filesystem staging file and run the
   configured Nginx executable with `-t -c <staged-config> -p <conf-dir>/`,
   bounded to ten seconds and killed on timeout.
7. Remove the staging file; re-read and hash `vhosts.conf`, and re-check the
   loaded worker generation before returning evidence.

The Nginx preflight validates the route snippet in a standalone HTTP context.
It does not merge every operator include from a production `nginx.conf`, nor
prove module parity against a different process executable. Production
composition must keep the configured binary and running process attested.

## Private identity handling

Caddy and Nginx both validate private identity paths and fingerprints. The
Caddy reader now returns bounded input buffers in `Zeroizing<Vec<u8>>` directly,
so a file-growth race cannot cause a private-key buffer reallocation that
leaves the previous allocation uncleared. The Nginx reader already used the
same bounded zeroizing allocation. Candidate JSON/config contains file paths
and fingerprints, never raw private-key bytes.

## Validation

- `verify-runtime-p11-28j.py`: source-contract, dependency metadata and test
  wiring checks.
- Existing P09–P11 static/SQLite validation chain: retains all earlier
  migration and focused increment checks.
- `verify-runtime-p11-28j-nginx-runtime.py`: optional runtime smoke check; it
  extracts the actual Nginx renderer raw template, expands its fixed fields,
  generates real CA/client certificate fixtures using OpenSSL and runs the
  available `nginx -t` parser.
- Rust `fmt/check/test/clippy` still require the pinned Rust toolchain and were
  not performed in this environment.

## Explicit non-goals and remaining gaps

This increment does not implement the remote host controller, durable host
operation journal, mTLS request-to-controller dispatch, authenticated prepare
or activation receipt, Caddy admin mutation, Nginx publish/reload, independent
active route transaction readback, restore/compensation or public promotion.
The actual Slice 33/P11.27b gateway source has not been merged; this remains a
Slice 26-derived archive. Public proxy promotion must remain disabled.
