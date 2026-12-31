# AKS Kaveon/Trino qualification

This chart adds a pinned Trino 483 coordinator and workers for an isolated AKS
comparison. Install it alongside the `kaveon-benchmark-engine` Engine release;
both must target temporary nodes labeled `workload=kaveon-benchmark-coordinator`
and `workload=kaveon-benchmark-worker`. The comparison runner refuses to scale
the live `kaveon-coordinator` or `kaveon-worker` StatefulSets, requires the
production Engine to be Ready before starting, rejects unrelated workloads on
benchmark worker nodes, and records production StatefulSet identity, template,
and replica state before and after the run. A run is invalid if production
changes during it. Keep the live Studio Engine serving throughout.

The runner alternates the isolated benchmark Engine and Trino by round, runs
only one engine at a time on the declared worker nodes, warms the newly
activated engine, and restores only the benchmark StatefulSets in all exit
paths. `runner.policy.workerCount` must match the dedicated labeled worker nodes and both isolated releases; pass
`--worker-count` to preflight to declare it. Kaveon activation waits for all
workers to advertise the coordinator's current catalog snapshot.

The preflight requires Trino's coordinator and worker requests and limits to
match the isolated Kaveon benchmark StatefulSets exactly. Use
`infra/helm/kaveon-trino-benchmark/values-work-dev.yaml` together with
`infra/helm/kaveon-engine/values-aks-benchmark.yaml`; their resource requests
and limits are matched for the declared worker profile. The preflight requires
both coordinators and workers to select benchmark-only nodes, a healthy system
pool, the declared number of worker nodes, one known SKU within each pool,
immutable images, distinct-node worker spreading, and no unrelated workloads
on benchmark worker nodes. Coordinator and worker pools may use different VM
sizes; the two engines must still have identical requests and limits per role.
The benchmark pools are tainted `kaveon.io/benchmark=true:NoSchedule`; only
the two explicitly tolerant Engine pods can land there. The production Kaveon
Engine remains on its own nodes and is verified unchanged.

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
The runner registers the pre-existing Delta tables with Trino's opt-in
`system.register_table` procedure, so registration never rewrites fixture data.

## One-time tools and variables

Use the Work AKS coordinates below and resolve the current ACR, ADLS account,
identity client ID, and image digests from the live cluster immediately before
the run. Do not use the personal subscription or copy digests from old
qualification reports.

```powershell
$subscription = "<work-subscription-id>"
$resourceGroup = "<work-resource-group>"
$cluster = "<work-aks-cluster>"
$registry = "<current-work-acr-name>"
$account = "<authorized-work-fixture-storage-account>"
$namespace = "kaveon"
$engineRelease = "kaveon-benchmark-engine"
$release = "kaveon-benchmark"
$runId = "run-20261129-a1" # choose a new lowercase DNS label for every run
$workerCount = 2
$prefix = "benchmarks/$runId"
$engineClientId = "<existing-kaveon-engine-workload-identity-client-id>"
$lakeClientId = "<external-lake-workload-identity-client-id>"
$lakeTenantId = "<external-lake-tenant-id>"
$apiDigest = "<current-work-api-image-digest>"
```

The qualification virtual environment at `engine/qualification/venv`, Azure
CLI, Helm 3, and the Work Azure login are required. Add temporary fixed-size
AKS pools for the comparison (the Work subscription is the target; do not
touch the personal subscription):

```powershell
az aks nodepool add --subscription $subscription --resource-group $resourceGroup `
  --cluster-name $cluster --name benchcoord --mode User --node-count 1 `
  --node-vm-size Standard_D4s_v5 --labels workload=kaveon-benchmark-coordinator `
  --node-taints kaveon.io/benchmark=true:NoSchedule
az aks nodepool add --subscription $subscription --resource-group $resourceGroup `
  --cluster-name $cluster --name benchwork --mode User --node-count $workerCount `
  --node-vm-size Standard_D4s_v5 --labels workload=kaveon-benchmark-worker `
  --node-taints kaveon.io/benchmark=true:NoSchedule
```

Use `values-aks-benchmark.yaml` for the Engine release and
`values-work-dev.yaml` for Trino; they pin both engines to those pools and match
pod resources. The fixture directory is private and gitignored. It contains a
short-lived caller token; delete it after upload. After archiving the report and
verifying production stayed Ready, remove only the temporary pools:

```powershell
az aks nodepool delete --subscription $subscription --resource-group $resourceGroup `
  --cluster-name $cluster --name benchwork --yes
az aks nodepool delete --subscription $subscription --resource-group $resourceGroup `
  --cluster-name $cluster --name benchcoord --yes
```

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

Create separate short-lived credentials for the benchmark Engine and Trino.
The Engine secret generator uses the Python CA bundle; it does not launch
Docker. The existing production Engine auth and TLS secrets are mounted
read-only only for the runner's live-query guard.

```powershell
az aks command invoke --subscription $subscription --resource-group $resourceGroup `
  --name $cluster --file "tmp/$runId/manifest-configmap.json" `
  --command "kubectl apply -f manifest-configmap.json" -o json
python scripts/aks-test-secrets.py --release-name $engineRelease --namespace $namespace `
  --output "tmp/$runId/engine-secrets"
az aks command invoke --subscription $subscription --resource-group $resourceGroup `
  --name $cluster --file "tmp/$runId/engine-secrets/secrets.json" `
  --command "kubectl apply -f secrets.json" -o json
python scripts/aks-trino-benchmark-secret.py --release $release `
  --output "tmp/$runId/trino-secret.json"
az aks command invoke --subscription $subscription --resource-group $resourceGroup `
  --name $cluster --file "tmp/$runId/trino-secret.json" `
  --command "kubectl apply -f trino-secret.json" -o json
```

## Build immutable images with ACR

Build the current Engine source in ACR and resolve the pushed digest. This uses
Azure's remote build service; no local Docker daemon is involved.

```powershell
az acr build --registry $registry --image "kaveon-engine:$runId" `
  --file Dockerfile engine
$kaveonDigest = az acr repository show --name $registry `
  --image "kaveon-engine:$runId" --query digest -o tsv
if ($kaveonDigest -notmatch '^sha256:[a-f0-9]{64}$') { throw "Engine digest was not resolved" }

```

The runner image is based on the current API image and installs the pinned
stock Trino DB-API client dependencies used by the result-contract gate. Those
packages are isolated to the benchmark runner; the API image is not changed.
Build it in the existing ACR:

```powershell
az acr build --registry $registry --image "kaveon-benchmark-runner:$runId" `
  --file engine/qualification/cloud_runner.Dockerfile `
  --build-arg "BASE_IMAGE=$registry.azurecr.io/kaveon-api@$apiDigest" `
  engine/qualification
$runnerDigest = az acr repository show --name $registry `
  --image "kaveon-benchmark-runner:$runId" --query digest -o tsv
if ($runnerDigest -notmatch '^sha256:[a-f0-9]{64}$') { throw "Runner digest was not resolved" }
```

Import the pinned upstream Trino manifest into the existing ACR when the cluster
enforces an allowed-registry policy. Import preserves the digest and does not
change subscription policy:

```powershell
$trinoDigest = "sha256:db58cc93e593a2706553745f276bb119c9810e69918be56ecde088ba7ccb0534"
az acr import --subscription $subscription --name $registry `
  --source "docker.io/trinodb/trino@$trinoDigest" `
  --image "trino:483"
```

Install the isolated Engine and Trino releases. Trino starts parked at zero
replicas; the runner activates only the isolated releases. The Azure CLI
accepts one file attachment, so package both charts as an uncompressed tar:

```powershell
tar -cf "tmp/$runId/kaveon-trino-benchmark-chart.tar" `
  -C infra/helm kaveon-trino-benchmark kaveon-engine
az aks command invoke --subscription $subscription --resource-group $resourceGroup `
  --name $cluster --file "tmp/$runId/kaveon-trino-benchmark-chart.tar" `
  --command "tar -xf kaveon-trino-benchmark-chart.tar && helm upgrade --install $engineRelease ./kaveon-engine --namespace $namespace -f ./kaveon-engine/values-aks-benchmark.yaml --set-string image.repository=$registry.azurecr.io/kaveon-engine --set-string image.digest=$kaveonDigest --set-string workloadIdentity.clientId=$engineClientId --set-string externalLake.account=$account --set-string externalLake.clientId=$lakeClientId --set-string externalLake.tenantId=$lakeTenantId --set workers.replicas=$workerCount --wait --timeout 10m && helm upgrade --install $release ./kaveon-trino-benchmark --namespace $namespace -f ./kaveon-trino-benchmark/values-work-dev.yaml --set trino.workers=0 --set runner.policy.workerCount=$workerCount --set-string trino.image.repository=$registry.azurecr.io/trino --set-string trino.image.digest=$trinoDigest --set-string trino.storage.account=$account --set-string trino.storage.workloadIdentityClientId=$lakeClientId --set-string trino.storage.workloadIdentityTenantId=$lakeTenantId --set-string runner.kaveon.externalLakeClientId=$lakeClientId --set-string runner.kaveon.externalLakeTenantId=$lakeTenantId --set-string runner.kaveon.expectedImageDigest=$kaveonDigest --wait --timeout 10m" -o json
```

When the AKS workload identity reads a lake in another Entra tenant, configure
the benchmark Engine, the Trino Azure filesystem, and the runner's object
verification with the same external lake client and tenant. They all use the
projected token from the existing `kaveon-engine` service account; do not change
that shared service account annotation, because production Engine pods use it
too. Trino's `DEFAULT` Azure credential reads `AZURE_CLIENT_ID`,
`AZURE_TENANT_ID`, and the webhook-projected token file from its environment.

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
  --namespace $namespace --release $release --engine-release $engineRelease `
  --manifest "tmp/$runId/manifest.json" `
  --kaveon-image-digest $kaveonDigest --workload-identity-client-id $engineClientId `
  --worker-count $workerCount `
  --output "tmp/$runId/preflight.json"
```

Do not create the Job unless this exits zero. The runner checks production
Kaveon for queued/running queries before and after each measured operation. A
production query, missing auth, invalid response, or changed production
StatefulSet invalidates the entire run; the runner never scales production.

## Run and gate

```powershell
az aks command invoke --subscription $subscription --resource-group $resourceGroup `
  --name $cluster --file "tmp/$runId/kaveon-trino-benchmark-chart.tar" `
  --command "tar -xf kaveon-trino-benchmark-chart.tar && helm upgrade --install $release ./kaveon-trino-benchmark --namespace $namespace -f ./kaveon-trino-benchmark/values-work-dev.yaml --set runner.policy.workerCount=$workerCount --set-string trino.image.repository=$registry.azurecr.io/trino --set-string trino.image.digest=$trinoDigest --set-string trino.storage.account=$account --set-string trino.storage.workloadIdentityClientId=$lakeClientId --set-string trino.storage.workloadIdentityTenantId=$lakeTenantId --set-string runner.kaveon.externalLakeClientId=$lakeClientId --set-string runner.kaveon.externalLakeTenantId=$lakeTenantId --set runner.enabled=true --set-string runner.runId=$runId --set-string runner.image.repository=$registry.azurecr.io/kaveon-benchmark-runner --set-string runner.image.digest=$runnerDigest --set-string runner.kaveon.expectedImageDigest=$kaveonDigest --wait=false" -o json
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

That command and gate are for the **extended 12-query publication workload**.
For a manifest with `workload: existing-504m-delta`, the runner requires the
separate frozen 504M policy. Add these values to the Helm command above; chart
defaults will fail closed before measuring because they belong to the other
workload:

```powershell
--set runner.policy.workerCount=$workerCount `
--set runner.policy.warmups=1 `
--set runner.policy.repetitionsPerRound=4 `
--set runner.policy.rounds=5 `
--set runner.policy.throughputRepeats=1 `
--set runner.policy.concurrency=4 `
--set-string runner.policy.targetRatio=1.0
```

This profile records five activation-first samples and twenty steady latency
samples per query and engine, plus five full-corpus throughput rounds at
concurrency four. The activation-first sample does not prove a cold ADLS or
node cache. Do not run `trino_cloud_claim_gate.py` on this report: it validates
the different 12-query workload. For 504M, use the runner report's
`performance_target` and `runtime_integrity_gates`; a performance win requires
every declared query to beat Trino at both median and p95 and exact-result
corpus throughput to be strictly higher.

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
measured alone on the declared worker nodes, apply
`infra/aks/kaveon-time-to-answer-job.yaml` as its header describes, then
restore Kaveon and park Trino again. Copy `/results/time-to-answer.json` off
the results claim before disabling the runner, which removes the claim.

The DLM side of every record is the portal-measured time for the question:
a context answer (no scan) or a live statement on KaveonDB with the three
workers alone. Publish the two sides together, never the ratio alone.

