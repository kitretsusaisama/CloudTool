# Sovereign three-node rqlite topology (P21)

This is a **one-voting-node-per-host** systemd template. Do not run all three
voters on one VPS and call it high availability: that shares a failure domain
and does not protect against host, disk, hypervisor, or zone loss.

## Topology contract

- Three stable, unique node IDs: `node-1`, `node-2`, `node-3`.
- Three voting members. Quorum is two. One voter failure is tolerated; two
  voter failures stop writes by design.
- Place members in independent host/zone failure domains but keep network
  latency low and predictable. Do not stretch a latency-sensitive Raft quorum
  across distant regions without a measured failure/latency budget.
- Persist each node's data directory on its own durable disk. Never share one
  data directory or block device among nodes.
- Set explicit `HTTP_ADV` and `RAFT_ADV` routable names. The `0.0.0.0` bind
  addresses are not advertised addresses.
- TCP 4001 (HTTP API) is reachable only from authorized control-plane clients
  and cluster peers. TCP 4002 (Raft) is reachable only from the three voters.
  Neither port is public internet ingress.
- HTTPS client authentication and node-to-node mutual TLS are mandatory in
  the supplied service template. Certificates/keys come from an operator PKI;
  this repository does not generate or silently trust certificates.
- The same `auth.json` ACL must be installed on every node. Health inspection
  uses a dedicated `status` user. Node join uses a separate restricted identity.
  The join identity is privileged: rqlite may remove a pre-existing node during
  a join, so only a trusted cluster automation principal may hold it.
- Run rqlite as a dedicated non-root `rqlite` account. State, ACL and private
  key files must be inaccessible to untrusted local users.

## Install pinned rqlite

The P21 baseline pins **rqlite v10.7.4**. The release version and SHA-256
checksums are pinned in `scripts/install-rqlite.sh`. The script downloads only
from the official GitHub release over HTTPS, verifies the archive digest before
extracting, rejects unsafe archive paths, and installs `rqlited` and `rqlite`.

```bash
sudo ./scripts/install-rqlite.sh
sudo useradd --system --home /var/lib/sovereign/rqlite --shell /usr/sbin/nologin rqlite
sudo install -d -o root -g rqlite -m 0750 /etc/sovereign/rqlite
sudo install -d -o root -g rqlite -m 0750 /etc/sovereign/rqlite/pki
sudo install -m 0640 deploy/ha/auth.json.example /etc/sovereign/rqlite/auth.json
```

Replace all `REPLACE_...` passwords with independently generated secrets. Do
not reuse the node-join password as the health or administrative password. The
ACL is a template, not a production-ready secret file.

## Configure each of the three hosts

1. Provision unique HTTP and Raft peer certificates from your private CA. The
   HTTP certificate SAN must match that host's advertised API DNS name. The
   peer certificates must satisfy the shared `rqlite-node` peer identity rule
   used by the service template.
2. Copy `node.env.example` to `/etc/sovereign/rqlite/node-1.env`, `node-2.env`,
   or `node-3.env`. Change `NODE_ID`, `HTTP_ADV`, `RAFT_ADV`, and certificate
   paths for each host. Keep `JOIN_ADDRS` and `bootstrap-expect=3` identical.
3. Install the same ACL at `/etc/sovereign/rqlite/auth.json` on all three
   hosts, owner `root:rqlite`, mode `0640`. The node's local ACL file is also
   the credential source for `-join-as=sovereign-join`; the joining node sends
   that identity to the existing cluster. The health identity remains separate.
   Private keys must be `root:rqlite`
   mode `0640` or more restrictive and readable only by the service account.
4. Install `rqlite@.service` as `/etc/systemd/system/rqlite@.service` for
   initial three-voter bootstrap. Install `rqlite-read-replica@.service` for
   the safe replacement path. The optional `rqlite-voter-join@.service` is an
   exceptional direct-voter path and is not used by normal replacement.
   Both join units omit `-bootstrap-expect=3` and can join only an existing
   cluster.
5. Start only after all three hosts, DNS names, firewalls, PKI and ACL files are
   ready:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now rqlite@node-1
```

Run the equivalent `rqlite@node-2` and `rqlite@node-3` commands on the other
hosts. `-bootstrap-expect=3` means a fresh cluster will wait for all three
members before initial bootstrap. Do not reduce this to one to make a partial
cluster appear operational.

## Replace a voter (safe non-voter-first 3 -> 4 -> 3 operation)

The default replacement path joins a new node as a non-voting read replica. It
must not change the original three-voter quorum until the new member is
reachable and has been independently checked for replication catch-up and
application readiness.

1. Provision a new node identity and environment file with
   `sovereign ha provision-replacement`. The environment is rendered for
   `rqlite-read-replica@.service`, uses `-raft-non-voter`, omits
   `-bootstrap-expect`, and references the separate `sovereign-replica-join`
   ACL user with only `join-read-only` permission.
2. Record `sovereign ha join-read-replica-intent` on the operator host, passing
   the three existing failure-domain labels from the authoritative
   infrastructure inventory. Save its operation ID in the change record.
3. Install the same ACL/PKI policy on the replacement and start
   `rqlite-read-replica@<new-node-id>.service` on that host.
4. Run `sovereign ha verify-read-replica-join` with the saved operation ID.
   This proves that the node is visible, reachable and non-voting while the
   three-voter quorum remains intact. Separately inspect `/status`, replication
   progress, database integrity and application-level readiness on the new
   host before promotion; topology reachability alone is not proof of catch-up.
5. Run `sovereign ha promote-read-replica` with the verified join operation
   ID. Proceed only when four voters are reachable and one leader is visible.
6. Demote a reachable non-leader old voter with `sovereign ha demote-voter`,
   supplying the verified **promotion** operation ID. Confirm the original
   three-voter quorum is restored.
7. Stop the demoted node, verify its daemon has no pending local side effects,
   record the explicit drain attestation, and remove the non-voting record.
8. Keep the old node's data directory sealed for the retention period; do not
   reintroduce it as a voter.

The direct voter-join unit is not the normal replacement path. It increases
quorum requirements before the new node's catch-up has been established and
must be treated as an exceptional, separately reviewed operation.

On interruption, inspect `sovereign ha pending-operations`. Reconcile only
from fresh topology with `sovereign ha reconcile-operation`. The reconciliation
command never retries the membership API call. If the postcondition cannot be
proven, stop and escalate; do not delete journal evidence or run a second join.

## Inspect from Sovereign

On the Sovereign operator host, install credentials through the host's secret
manager or a root-owned environment file, not the shell history:

```text
SOVEREIGN_HA_SEEDS=https://ha-1.internal.example:4001,https://ha-2.internal.example:4001,https://ha-3.internal.example:4001
SOVEREIGN_HA_USERNAME=sovereign-health
SOVEREIGN_HA_PASSWORD=<secret supplied by secret manager>
SOVEREIGN_HA_CLIENT_IDENTITY=/etc/sovereign/pki/sovereign-health-client.pem
SOVEREIGN_HA_CA_CERT=/etc/sovereign/pki/rqlite-http-ca.pem
```

Then run:

```bash
sovereign ha status
sovereign --format json ha status
```

The command only reads `/nodes?ver=2`. The `api_addr` values returned by
rqlite are treated as informational metadata (some rqlite examples serialize
them with an `http://` prefix even when HTTPS is enabled); Sovereign never dials
those values. Actual requests go only to the operator-configured HTTPS seeds.
The configured health identity needs rqlite's `status` and `ready` permissions
(the latter is used by replacement promotion's `readyz?sync` barrier) and must
present a client certificate because the
provided service template requires both HTTP mTLS and ACL authentication. The
client identity PEM must contain its certificate and private key and be mode
`0600` (or more restrictive). Configure the same identity and CA paths in the
service manager, not in shell history. A healthy report requires exactly three voting
members, all three reachable, and exactly one reachable leader. One failed
voter is `degraded` (quorum retained, no remaining fault tolerance); fewer
than two reachable voters, no reachable leader, or a membership mismatch is
`unavailable`.

## Hard operational prohibitions

- Never open or modify rqlite's `db.sqlite` directly. All database interaction
  must use its HTTP API. Never point SQLx at an rqlite node data directory.
- Never configure single-node fallback writes when the HA cluster loses
  quorum. That creates two authorities and makes later reconciliation unsafe.
- Never remove a voting node just because a short timeout elapsed. Operator
  reconfiguration needs a separate reviewed command, a known quorum, and an
  evidence-backed recovery plan.
- Never enable queued writes for the control-plane state machine: rqlite's
  documentation identifies them as a durability/performance trade-off.
- The P21 rqlite operation store remains opt-in and operation-level; the broad
  `StoragePort` and `JobPort` have not been migrated. Do not enable HA as the
  authoritative production database until adapter parity, fencing enforcement,
  migration, backup/restore, and live failover gates in
  `docs/plans/features/21-high-availability.md` have passed.

## Operator identity configuration

All identities share only the configured seed list and private CA. Give each
role its own Basic Auth credentials and mTLS client certificate; do not copy
the health identity into the membership/data/backup/load roles.

| Purpose | Environment prefix | ACL permissions |
|---|---|---|
| Topology inspection | `SOVEREIGN_HA_*` | `status` |
| Membership administration | `SOVEREIGN_HA_MEMBERSHIP_*` | `status`, `ready`, `promote`, `demote`, `remove` |
| Application data primitives | `SOVEREIGN_HA_DATA_*` | `status`, `query`, `execute` |
| Backup export | `SOVEREIGN_HA_BACKUP_*` | `status`, `backup` |
| Isolated migration/restore | `SOVEREIGN_HA_LOAD_*` | `status`, `query`, `execute`, `load` |

Every prefix uses role-specific `_USERNAME`, `_PASSWORD`, and `_CLIENT_IDENTITY`
variables. `SOVEREIGN_HA_SEEDS` and `SOVEREIGN_HA_CA_CERT` are common. Inject
credentials via a secret manager or root-controlled service environment. Never
place passwords in command-line flags, checked-in files or shell history.

## Operator command examples

Initial node provisioning (run for each node, selecting that node ID from the
same reviewed three-node inventory):

```bash
sudo sovereign ha provision-initial \
  --inventory /etc/sovereign/rqlite/cluster-inventory.json \
  --node-id node-1 \
  --data-dir /var/lib/sovereign/rqlite/node-1 \
  --environment-file /etc/sovereign/rqlite/node-1.env \
  --confirm 'PROVISION node-1'
```

Replacement provisioning must receive the three existing voter Raft addresses
and three existing failure-domain labels from the infrastructure inventory.
The new node's `failure_domain` must be distinct:

```bash
sudo sovereign ha provision-replacement \
  --spec /etc/sovereign/rqlite/node-4.json \
  --existing-raft ha-1.internal.example:4002 ha-2.internal.example:4002 ha-3.internal.example:4002 \
  --existing-failure-domain zone-1 zone-2 zone-3 \
  --data-dir /var/lib/sovereign/rqlite/node-4 \
  --environment-file /etc/sovereign/rqlite/node-4.env \
  --confirm 'PROVISION-REPLACEMENT node-4'
```

The provision command writes identity and non-secret environment data only. It
does not start the service or perform a membership mutation. Continue with the
journaled replacement procedure above.

The four-voter replacement window is a deliberate temporary risk: a four-voter
cluster needs three votes for quorum and loses write availability on a second
voter failure. Do not begin replacement while another node is degraded, during
another maintenance, or without a reviewed abort/recovery path.
