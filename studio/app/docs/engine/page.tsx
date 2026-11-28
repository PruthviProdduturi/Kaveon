import { Callout, Code, Diagram, PageHeader } from "../../../components/docs/prose";

export const metadata = { title: "Kaveon Engine" };

export default function EngineDocs() {
  return <div className="docs-prose">
    <PageHeader
      eyebrow="Engine"
      title="Kaveon Engine"
      lead="A distributed, vectorized SQL engine in Rust. It plans queries, reads lake data in place, and executes Arrow workloads across a coordinator and workers."
    />

    <Callout type="note">
      <strong>Available capabilities are bounded by tested scope.</strong> The current Work AKS candidate passed a
      pinned SQL suite and a live ADLS workload. The exact image, results, and remaining qualification gaps are
      recorded in the Engine capability map and evidence page.
    </Callout>

    <Diagram
      src="/docs/architecture/kaveon-engine-pipeline.svg"
      alt="Kaveon Engine coordinator plans work for distributed workers, which scan lake files and exchange Arrow data"
      caption="The coordinator resolves a pinned table snapshot and schedules work. Workers scan and process Arrow batches; exchanges move bounded partitions between stages."
    />

    <h2>Start here</h2>
    <ul>
      <li><a href="/docs/engine/capabilities"><strong>Engine capabilities</strong></a> — available features, their tested boundaries, and what is coming soon.</li>
      <li><a href="/docs/engine/qualification">Qualification evidence</a> — image-specific results, environments, and limits.</li>
      <li><a href="/docs/engine/architecture">Technical manual</a> — architecture, SQL, distributed execution, storage, and memory.</li>
    </ul>

    <h2>Run locally</h2>
    <p>Use Docker Compose for a coordinator and workers, or install the CLI for embedded local mode.</p>
    <Code lang="bash">{`# Start the documented local Engine stack
docker compose up -d --build

# Connect the CLI to the coordinator
kaveon --server http://localhost:8081

# Or use embedded local mode
kaveon --local --data-dir ./data`}</Code>
    <p>See <a href="/docs/quickstart">Quickstart</a> for a runnable setup and <a href="/docs/installation">Deploy Kaveon</a> for deployment options.</p>
  </div>;
}
