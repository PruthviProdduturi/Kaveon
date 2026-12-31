import React, { useEffect, useMemo, useState } from "react";
import { format as formatSql } from "sql-formatter";

import { useChartBuilder } from "./ChartBuilderContext";

const SQLPreviewTabs: React.FC = () => {
  const [activeTab, setActiveTab] = useState<"sql" | "data" | "json">("sql");
  const { sqlPreview, datasetColumns, readOnly } = useChartBuilder();

  const {
    lastSql,
    runningSql,
    lastConfigJson,
    dataColumns,
    dataRows,
    isRunning,
    error,
    durationMs,
    fabricDurationMs,
  } = sqlPreview;

  const [liveElapsedMs, setLiveElapsedMs] = useState<number | null>(null);

  const coalesceDiagnostics = useMemo(() => {
    if (!lastSql) {
      return { hasMultiSemanticGroups: false, hasCoalesceInSql: false };
    }

    const groups: Record<string, number> = {};
    for (const col of datasetColumns) {
      if (!col.is_dimension) continue;
      const sem = (col.semantic_type || "").trim().toLowerCase();
      if (!sem || sem === "time") continue;
      groups[sem] = (groups[sem] || 0) + 1;
    }

    const hasMultiSemanticGroups = Object.values(groups).some((count) => count > 1);
    const hasCoalesceInSql = lastSql.toUpperCase().includes("COALESCE(");

    return { hasMultiSemanticGroups, hasCoalesceInSql };
  }, [datasetColumns, lastSql]);

  // These tabs only ever display, so they stay whole for a reader. Their copy
  // does not: it points at "Update chart", which in a read-only builder is
  // "Refresh data" — the same press, named for the only thing it can do.
  const runningLabel = readOnly ? "Refreshing…" : "Updating chart...";
  const runPrompt = readOnly ? "Refresh data" : "Update chart";

  const formatDurationMs = (ms?: number | null): string => {
    if (ms == null) return "";
    const seconds = ms / 1000;
    return `${seconds.toFixed(2)} s`;
  };

  useEffect(() => {
    if (!isRunning) {
      setLiveElapsedMs(null);
      return undefined;
    }

    const start = performance.now();
    setLiveElapsedMs(0);

    const id = window.setInterval(() => {
      setLiveElapsedMs(performance.now() - start);
    }, 100);

    return () => {
      window.clearInterval(id);
    };
  }, [isRunning]);

  /** The statement to display, and whether it is the one running now. */
  const shown = isRunning
    ? { sql: runningSql, live: true }
    : { sql: lastSql, live: false };

  const renderSql = () => {
    if (error) return (
      <details style={{ overflowWrap: "anywhere" }}>
        <summary style={{ color: "var(--error)", cursor: "pointer" }}>Query failed · View details</summary>
        <pre style={{ whiteSpace: "pre-wrap", fontSize: "inherit", marginTop: 8 }}>{error}</pre>
      </details>
    );
    // A run has started but the statement is still being generated: there is
    // no statement to show yet, which is not the same as there being none.
    if (isRunning && !shown.sql)
      return <div className="muted">Generating the statement…</div>;
    if (!shown.sql)
      return <div className="muted">{runPrompt} to see the generated SQL.</div>;

    // Format SQL for better readability
    let formattedSql: string;
    try {
      formattedSql = formatSql(shown.sql, {
        language: "tsql",
        tabWidth: 2,
        keywordCase: "upper",
        linesBetweenQueries: 2,
      });
    } catch {
      // Unformattable SQL is shown as written rather than not at all.
      formattedSql = shown.sql;
    }

    return (
      <div style={{ display: "flex", flexDirection: "column", height: "100%", minHeight: 0 }}>
        {coalesceDiagnostics.hasMultiSemanticGroups &&
          !coalesceDiagnostics.hasCoalesceInSql && (
            <div
              style={{
                marginBottom: 8,
                padding: "6px 8px",
                borderRadius: 6,
                // A tint of the warning colour over whatever is behind it,
                // rather than the fixed cream/amber/brown that rendered this
                // as a light block on a dark card.
                background: "rgba(245, 158, 11, 0.12)",
                border: "1px solid var(--warning, #f59e0b)",
                color: "var(--text-primary)",
                fontSize: 11,
              }}
            >
              This dataset has semantic dimensions backed by multiple tables, but the
              generated SQL does not contain a COALESCE expression. If you expect
              values to be coalesced across dimensions (e.g. Product names from
              multiple tables), double-check the dataset metadata.
            </div>
          )}
        {shown.live && (
          <div
            style={{
              marginBottom: 8,
              padding: "6px 8px",
              borderRadius: 6,
              background: "rgba(var(--accent-rgb), 0.10)",
              border: "1px solid rgba(var(--accent-rgb), 0.35)",
              color: "var(--text-secondary)",
              fontSize: 11,
              display: "flex",
              alignItems: "center",
              gap: 6,
            }}
          >
            <i className="fas fa-circle-notch fa-spin" style={{ color: "var(--accent)" }} />
            <span>
              {runningLabel.replace(/\.\.\.$/, "")} — this is the statement running now
              {liveElapsedMs != null ? `, ${formatDurationMs(liveElapsedMs)} so far` : ""}.
            </span>
          </div>
        )}
        <pre
          style={{
            background: "var(--bg-surface)",
            color: "var(--text-primary)",
            borderRadius: 8,
            padding: 8,
            fontSize: 12,
            width: "100%",
            boxSizing: "border-box",
            overflow: "auto",
            border: "1px solid var(--border)",
            flex: 1,
            minHeight: 0,
            margin: 0,
          }}
        >
          {formattedSql}
        </pre>
      </div>
    );
  };

  const renderData = () => {
    if (error) return <div className="muted">No results. Open SQL for error details.</div>;
    if (isRunning) return <div className="muted">{runningLabel}</div>;
    if (!dataColumns.length)
      return <div className="muted">No data yet. {runPrompt} to preview rows.</div>;

    return (
      <div
        className="results-table-container"
        style={{ height: "100%", width: "100%", boxSizing: "border-box", overflow: "auto" }}
      >
        <table className="results-table">
          <thead>
            <tr>
              {dataColumns.map((col) => (
                <th key={col}>{col}</th>
              ))}
            </tr>
          </thead>
          <tbody>
            {dataRows.map((row, idx) => (
              // eslint-disable-next-line react/no-array-index-key
              <tr key={idx}>
                {row.map((cell, j) => {
                  const raw = cell === null || cell === undefined ? "" : String(cell);
                  const parsed =
                    raw.trim() !== "" && !Number.isNaN(Number.parseFloat(raw))
                      ? Number.parseFloat(raw)
                      : null;
                  const isNumeric = parsed !== null;

                  return (
                    <td key={j} className={isNumeric ? "numeric-cell" : undefined}>
                      {raw}
                    </td>
                  );
                })}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    );
  };

  const renderJson = () => {
    if (!lastConfigJson)
      return (
        <div className="muted">
          {readOnly
            ? "Config JSON will appear once the chart's query has run."
            : "Config JSON will appear after updating the chart."}
        </div>
      );
    return (
      <pre
        style={{
          background: "var(--bg-surface)",
          color: "var(--text-primary)",
          borderRadius: 8,
          padding: 8,
          fontSize: 12,
          height: "100%",
          width: "100%",
          boxSizing: "border-box",
          overflow: "auto",
          border: "1px solid var(--border)",
        }}
      >
        {JSON.stringify(lastConfigJson, null, 2)}
      </pre>
    );
  };

  return (
    <div className="sql-preview">
      <div className="sql-preview-header">
        <div className="sql-preview-tabs">
          <button
            type="button"
            onClick={() => setActiveTab("sql")}
            className={
              activeTab === "sql" ? "sql-tab sql-tab-active" : "sql-tab sql-tab-muted"
            }
          >
            SQL
          </button>
          <button
            type="button"
            onClick={() => setActiveTab("data")}
            className={
              activeTab === "data" ? "sql-tab sql-tab-active" : "sql-tab sql-tab-muted"
            }
          >
            Data
          </button>
          <button
            type="button"
            onClick={() => setActiveTab("json")}
            className={
              activeTab === "json" ? "sql-tab sql-tab-active" : "sql-tab sql-tab-muted"
            }
          >
            JSON config
          </button>
          {isRunning && liveElapsedMs != null && (
            <span className="sql-preview-runtime">
              Running {formatDurationMs(liveElapsedMs)}
            </span>
          )}
          {!isRunning && durationMs != null && !Number.isNaN(durationMs) && (
            <span className="sql-preview-runtime is-idle">
              <span className="sql-runtime-chip">
                <span className="sql-runtime-dot sql-runtime-dot-total" />
                <span>Last run {formatDurationMs(durationMs)}</span>
              </span>
              {fabricDurationMs != null && !Number.isNaN(fabricDurationMs) && (
                <span className="sql-runtime-chip sql-runtime-fabric-text">
                  <span className="sql-runtime-dot sql-runtime-dot-fabric" />
                  <span>Server {formatDurationMs(fabricDurationMs)}</span>
                </span>
              )}
            </span>
          )}
        </div>
        {/* Update chart lives in the DATA/CUSTOMIZE card — no duplicate here. */}
      </div>
      <div className="sql-preview-body">
        {activeTab === "sql" && renderSql()}
        {activeTab === "data" && renderData()}
        {activeTab === "json" && renderJson()}
      </div>
    </div>
  );
};

export default SQLPreviewTabs;
