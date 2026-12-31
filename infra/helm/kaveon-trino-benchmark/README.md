# AKS Kaveon/Trino qualification

This chart adds a pinned Trino 483 coordinator and three workers to Work AKS
`<resource-group>/<aks-cluster>`. Both Trino StatefulSets stay at zero replicas until a
runner Job holds the benchmark lease. The runner alternates Kaveon and Trino by
round, runs only one engine at a time on the three existing worker nodes, warms
the newly activated engine, and restores the original Kaveon replica counts in
all exit paths. It never creates or resizes an AKS node pool.
Kaveon activation waits for all workers to advertise the coordinator's current
catalog snapshot, in addition to ordinary worker readiness.

The role budgets exactly mirror `infra/helm/kaveon-engine`: coordinator requests
500m CPU/1 GiB and limits 2 CPU/4 GiB; each worker requests 1 CPU/2 GiB and
limits 3 CPU/6 GiB. The preflight requires a system pool, three worker nodes,
one node SKU, immutable images, three-way worker spreading, and the same three
worker nodes for both engines in every round. The actual system-pool size is
recorded rather than fixed at one node. The runner records the non-DaemonSet
co-tenants on worker nodes and fails if that baseline changes between engine
phases. The coordinator shares ordinary system-node background load in both
engine phases.

Trino uses the same `kaveon-engine` service account and Azure workload identity
as Kaveon. Client traffic is TLS protected and password authenticated; Trino
node traffic uses its separate shared secret and required internal TLS. Its
Delta catalog reads the fixture from ADLS with the Trino native
Azure filesystem. The generated fixture stores a Parquet file plus a minimal
Delta log for each table. Kaveon reads those Parquet objects directly; Trino's
external Delta tables resolve to those exact objects. The runner verifies every
blob's byte length and create-time SHA-256 metadata immediately before the run.
Trino's native local filesystem is enabled only for its ephemeral file-metastore
directory; measured table bytes remain in ADLS.
This chart's current publication fixture is synthetic and has 5 million rows;
it is not the 504-million-row Delta workload. A passing report here is not
evidence for the 504M workload. The runner registers the pre-existing Delta tables with Trino's opt-in
`system.register_table` procedure, so registration never rewrites fixture data.

## One-time tools and variables

Use the selected subscription and current image and storage identities. Do not
change Azure policy, firewall rules, node counts, or SKUs for this run. Resolve
the ACR and storage account from the current deployment and its authorized
ADLS source; old run records and example digests are not deployment inputs.

```powershell
$subscription = "<subscription-id>"
$resourceGroup = "<resource-group>"
$cluster = "<aks-cluster>"
$registry = "<current-work-acr-name>"
$account = "<authorized-fixture-storage-account>"
$namespace = "kaveon"
$release = "kaveon-benchmark"
$runId = "run-yyyymmdd-a1" # choose a new lowercase DNS label for every run
$prefix = "benchmarks/$runId"
$kaveonDigest = "<current-kaveon-engine-image-digest>"
$apiDigest = "<current-api-image-digest>"
```

The qualification virtual environment at `engine/qualification/venv`, Azure CLI, Helm 3,
and the existing Azure login are required. The fixture directory is private and
gitignored. It contains a short-lived caller token; delete it after upload.

## Build and upload the immutable fixture

```powershell
& engine/qualification/venv/Scripts/python.exe engine/qualification/aks_cloud_fixture.py `
  --account $account --container silver --prefix $prefix `
  --rows 5000000 --customers 100000 --output "tmp/$runId"

az aks command invoke --subscription $subscription --resource-group $resourceGroup `
  --name $cluster --file "tmp/$runId/upload-bundle.tar.gz" `
  --command "mkdir -p /tmp/$runId && tar -xzf upload-bundle.tar.gz -C /tmp/$runId && sh /tmp/$runId/kaveon-benchmark-upload/run.sh" -o json `
  | Set-Content "tmp/$runId/upload-command.json"
```

The upload uses `If-None-Match: *`; an existing object makes it fail rather than
replace prior benchmark data. Check `exitCode == 0` and retain the command JSON.
If the AKS command attachment limit rejects the generated archive, use an
approved runner inside the allowed subnet to upload the same files with the
same create-only headers. Do not open the storage firewall.

Apply the small manifest ConfigMap and the private Trino authentication and TLS
secrets through the same authenticated AKS command path:

```powershell
az aks command invoke --subscription $subscription --resource-group $resourceGroup `
  --name $cluster --file "tmp/$runId/manifest-configmap.json" `
  --command "kubectl apply -f manifest-configmap.json" -o json
python scripts/aks-trino-benchmark-secret.py --release $release `
  --output "tmp/$runId/trino-secret.json"
az aks command invoke --subscription $subscription --resource-group $resourceGroup `
  --name $cluster --file "tmp/$runId/trino-secret.json" `
  --command "kubectl apply -f trino-secret.json" -o json
```

The generated Trino server certificate is valid for 90 days. The client-contract
workflow creates and applies a fresh TLS-only certificate before each lease,
then restarts Trino when it was already running. For a manually run performance
benchmark, regenerate and apply the TLS/auth manifests before a run if the
existing certificate is expired; the manual generator also rotates the
qualification password in the auth Secret.

## Build the runner and park Trino

The performance runner has only Python standard-library dependencies. Build it
in the existing ACR from the already-pinned API image; no local Docker runtime
is used:

```powershell
az acr build --registry $registry --image "kaveon-benchmark-runner:$runId" `
  --file engine/qualification/cloud_runner.Dockerfile `
  --build-arg "BASE_IMAGE=$registry.azurecr.io/kaveon-api@$apiDigest" `
  engine/qualification
$runnerDigest = az acr repository show --name $registry `
  --image "kaveon-benchmark-runner:$runId" --query digest -o tsv
if ($runnerDigest -notmatch '^sha256:[a-f0-9]{64}$') { throw "Runner digest was not resolved" }
```

## Trino client result contract on AKS

The DB-API compatibility corpus runs as a Kubernetes Job in the same namespace.
It reaches the Engine and Trino through in-cluster HTTPS Services, validates
both mounted CA bundles, and uses the credentials already provisioned for the
benchmark release. Start the **Engine — Trino client contract on Work AKS**
workflow with a short lowercase `run_id`. The workflow checks live digests and
readiness, builds the client image remotely in ACR from the running API image,
sets the Trino replica counts through Helm to one coordinator and three workers,
runs the Job, archives the complete report as a workflow artifact, and restores
the original Trino replica counts through Helm in cleanup. The workflow
serializes with the Engine deployment workflow and refuses an active performance
benchmark. No local container runtime is used.

The chart's `trino.coordinator.replicas` and `trino.worker.replicas` values
default to zero. Qualification workflows set these values to the leased
topology in the Helm release, so a later upgrade cannot silently reapply the
parked defaults. Cleanup writes the captured counts back through Helm and
confirms the StatefulSets converged before reporting restoration.

The Job refuses mutable image references, checks Trino 483 through
`/v1/info`, and writes the report to its results claim and logs between
`KAVEON_CLIENT_CONTRACT_REPORT_BEGIN` and
`KAVEON_CLIENT_CONTRACT_REPORT_END`. Archive the workflow artifact with the
run ID, fixture hash, Engine image digest and harness revision. The result
qualifies only the stock Python client's exact values and column signatures on
those images; it is not broad SQL or performance evidence.

Import the pinned upstream Trino manifest into the existing ACR when the cluster
enforces an allowed-registry policy. Import preserves the digest and does not
change subscription policy:

```powershell
$trinoDigest = "sha256:db58cc93e593a2706553745f276bb119c9810e69918be56ecde088ba7ccb0534"
az acr import --subscription $subscription --name $registry `
  --source "docker.io/trinodb/trino@$trinoDigest" `
  --image "trino:483"
```

Install the chart with Trino parked at zero replicas. The Azure CLI accepts one
file attachment, so package the chart as an uncompressed tar; the AKS command
environment does not guarantee that `gzip` is installed:

```powershell
tar -cf "tmp/$runId/kaveon-trino-benchmark-chart.tar" `
  -C infra/helm kaveon-trino-benchmark
az aks command invoke --subscription $subscription --resource-group $resourceGroup `
  --name $cluster --file "tmp/$runId/kaveon-trino-benchmark-chart.tar" `
  --command "tar -xf kaveon-trino-benchmark-chart.tar && helm upgrade --install $release ./kaveon-trino-benchmark --namespace $namespace --set-string trino.image.repository=$registry.azurecr.io/trino --set-string trino.image.digest=$trinoDigest --set-string trino.storage.account=$account --set-string runner.kaveon.expectedImageDigest=$kaveonDigest --wait --timeout 10m" -o json
```

The chart uses Trino's manual internal-TLS mode with a dedicated headless
Service and pod FQDNs. The generated certificate covers the client Service DNS
names and only the benchmark StatefulSet names beneath the private `kb`
headless Service. Its short name keeps the coordinator FQDN within Linux's
64-character hostname limit.
The same private CA validates both client and node traffic.

Run the read-only preflight. It addresses Azure by subscription, resource group,
and cluster name, so the unrelated local `kubectl` context cannot redirect it:

```powershell
python engine/qualification/aks_trino_benchmark_preflight.py `
  --subscription $subscription --resource-group $resourceGroup --cluster $cluster `
  --namespace $namespace --release $release --manifest "tmp/$runId/manifest.json" `
  --kaveon-image-digest $kaveonDigest --output "tmp/$runId/preflight.json"
```

Do not create the Job unless this exits zero. The Job temporarily interrupts the
test portal's Engine while it leases the existing Kaveon StatefulSets.

## Run and gate

```powershell
az aks command invoke --subscription $subscription --resource-group $resourceGroup `
  --name $cluster --file "tmp/$runId/kaveon-trino-benchmark-chart.tar" `
  --command "tar -xf kaveon-trino-benchmark-chart.tar && helm upgrade --install $release ./kaveon-trino-benchmark --namespace $namespace --set-string trino.image.repository=$registry.azurecr.io/trino --set-string trino.image.digest=$trinoDigest --set-string trino.storage.account=$account --set runner.enabled=true --set-string runner.runId=$runId --set-string runner.image.repository=$registry.azurecr.io/kaveon-benchmark-runner --set-string runner.image.digest=$runnerDigest --set-string runner.kaveon.expectedImageDigest=$kaveonDigest --wait=false" -o json
```

Poll without holding an ARM command open:

```powershell
az aks command invoke --subscription $subscription --resource-group $resourceGroup `
  --name $cluster --command "kubectl -n $namespace get job $release-$runId -o json" -o json
```

After the Job is complete, fetch and evaluate the report:

```powershell
python scripts/fetch-aks-trino-benchmark.py --subscription $subscription `
  --resource-group $resourceGroup --cluster $cluster --namespace $namespace `
  --job "$release-$runId" --output "tmp/$runId/report.json"
python engine/qualification/trino_cloud_claim_gate.py "tmp/$runId/report.json" `
  --output "tmp/$runId/claim-gate.json"
```

The gate requires twelve exact DuckDB reference hashes, 30 measured latency
samples per query and engine, six alternating throughput rounds, ten executions
of every query per round, concurrency four, matching role resources, pinned
images, verified blobs, distinct worker nodes, successful restoration, and a
ratio of at least 1.90. It always emits `claim_eligible=false` while the primary
metric remains proposed. A passing result applies only to this fixture, cache
policy, cluster, and recorded images.

The first live execution must also prove that Trino 483's Azure default
credential consumes the projected AKS workload-identity token and that its
file metastore can register the read-only external Delta locations. Those are
runtime integration checks, not facts established by a rendered manifest.
The runner records resource specifications, placement and image identity; it
does not collect Azure Monitor CPU/network/storage time series or Azure cost
exports. Retain those separately before any publication that discusses
utilization or cost.

Delete the private local bundle after preserving the non-secret manifest and
reports in the intended evidence store. Scaling or deleting the cluster,
changing policy, and deleting the existing Kaveon release or PVC are outside
this procedure.

## Time to answer on the product corpus

The fixture run measures engine against engine. The product question is
different: how long a person waits for an answer to one of the corpus
questions. `scripts/benchmark-time-to-answer.py` takes the corpus report
written by `scripts/qualify-dlm-questions.py` (route and seconds per question
as served through the portal, live SQL seconds on Kaveon) and executes the same
SQL on Trino through the read-only `opensource` Hive catalog
(`--set trino.opensource.enabled=true`), declared from
`infra/aks/kaveon-catalog-manifest.json` as external Parquet tables on the
same objects the Engine reads. Three timed executions after one warm-up per
statement; no row data leaves the cluster.

Run it inside the same leased window, after the runner Job has restored the
Kaveon replica counts: scale Kaveon to zero and Trino up by hand so Trino is
measured alone on the three worker nodes, apply
`infra/aks/kaveon-time-to-answer-job.yaml` as its header describes, then
restore Kaveon and park Trino again. Copy `/results/time-to-answer.json` off
the results claim before disabling the runner, which removes the claim.

The DLM side of every record is the portal-measured time for the question:
a context answer (no scan) or a live statement on KaveonDB with the three
workers alone. Publish the two sides together, never the ratio alone.

