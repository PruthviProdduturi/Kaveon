import React, { useRef, useCallback, useEffect } from "react";
import dynamic from "next/dynamic";
import { useChartBuilder } from "./ChartBuilderContext";
import { useTheme } from "../../contexts/ThemeContext";
import { applyChartTheme, chartTones } from "../../utils/echartsTheme";
import {
  GLOBE_MAP_NAME,
  GLOBE_SPHERE_REGION,
  MapProjectionMode,
  buildGlobeGeoJson,
  createOrthographicProjection,
  fitGeoLayout,
  nextProjectionMode,
} from "../../utils/mapProjection";
import { getPlugin } from "./chartPluginRegistry";
import { normaliseCountryName } from "../../utils/countryAliases";
import { normaliseUsState, normaliseNycBorough } from "../../utils/regionAliases";
import { startRender, endRender } from "../../utils/renderTelemetry";
import { encodeThumbnail, surfaceColor } from "../../utils/thumbnail";
import { msalFetch } from "../../utils/msalFetch";
import { API_BASE } from "../../config";

const WorldMapGlobe = dynamic(() => import("./WorldMapGlobe"), { ssr: false });

const ReactECharts = dynamic(() => import("echarts-for-react"), { ssr: false });

const formatDuration = (ms: number): string => {
  if (!Number.isFinite(ms) || ms <= 0) return "";

  const totalSeconds = ms / 1000;
  const hours = Math.floor(totalSeconds / 3600);
  const minutes = Math.floor((totalSeconds % 3600) / 60);
  const seconds = totalSeconds % 60;

  const minutesStr = String(minutes).padStart(2, "0");
  const secondsStr = seconds.toFixed(2).padStart(5, "0");

  if (hours > 0) {
    const hoursStr = String(hours).padStart(2, "0");
    return `${hoursStr}:${minutesStr}:${secondsStr}`;
  }

  return `${minutesStr}:${secondsStr}`;
};

interface BigNumberKpiCardProps {
  options: any;
  rows: (string | number | null)[][];
  columns: string[];
  chartType?: string;
}

// Inline sparkline SVG for big_number_trend with hover tooltip
const SparkLine: React.FC<{ values: number[]; color: string; rowLabels?: string[]; formatValue?: (v: number) => string; fill?: boolean }> = ({ values, color, rowLabels, formatValue, fill }) => {
  const [hoverIdx, setHoverIdx] = React.useState<number | null>(null);
  if (values.length < 2) return null;
  const W = 240, H = fill ? 120 : 56, PAD = fill ? 0 : 4;
  const min = Math.min(...values);
  const max = Math.max(...values);
  const range = max - min || 1;
  const toX = (i: number) => PAD + (i / (values.length - 1)) * (W - PAD * 2);
  const toY = (v: number) => PAD + (1 - (v - min) / range) * (H - PAD * 2);
  const linePts = values.map((v, i) => `${toX(i)},${toY(v)}`).join(' ');
  const fillPts = `${toX(0)},${H - PAD} ${linePts} ${toX(values.length - 1)},${H - PAD}`;
  const lastX = toX(values.length - 1);
  const lastY = toY(values[values.length - 1]);

  const hov = hoverIdx !== null ? hoverIdx : null;

  const gradId = `spark-grad-${fill ? 'f' : 's'}`;
  return (
    <div style={{ position: 'relative', display: fill ? 'block' : 'inline-block', width: fill ? '100%' : undefined, height: fill ? '100%' : undefined }}>
      {/* Hover tooltip */}
      {hov !== null && !fill && (
        <div style={{
          position: 'absolute',
          left: toX(hov) - 30,
          top: toY(values[hov]) - 34,
          background: '#1e293b',
          color: '#fff',
          fontSize: 11,
          fontWeight: 600,
          padding: '3px 8px',
          borderRadius: 5,
          whiteSpace: 'nowrap',
          pointerEvents: 'none',
          zIndex: 10,
          fontFamily: 'Inter, -apple-system, sans-serif',
        }}>
          {rowLabels?.[hov] ? `${rowLabels[hov]}: ` : ''}{formatValue ? formatValue(values[hov]) : values[hov].toLocaleString(undefined, { maximumFractionDigits: 2 })}
        </div>
      )}
      <svg
        width={fill ? '100%' : W} height={fill ? '100%' : H}
        viewBox={`0 0 ${W} ${H}`} preserveAspectRatio="none"
        style={{ overflow: 'visible', display: 'block', cursor: 'crosshair' }}
      >
        <defs>
          <linearGradient id={gradId} x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stopColor={color} stopOpacity={fill ? 0.35 : 0.22} />
            <stop offset="100%" stopColor={color} stopOpacity="0.02" />
          </linearGradient>
        </defs>
        <polygon points={fillPts} fill={`url(#${gradId})`} />
        <polyline points={linePts} fill="none" stroke={color} strokeWidth={fill ? 2 : 2.2} vectorEffect="non-scaling-stroke" strokeLinecap="round" strokeLinejoin="round" />
        {!fill && <circle cx={lastX} cy={lastY} r="3.5" fill={color} />}
        {/* Hover dot */}
        {hov !== null && (
          <circle cx={toX(hov)} cy={toY(values[hov])} r="4.5" fill={color} stroke="#fff" strokeWidth="1.5" />
        )}
        {/* Invisible hover zones for each data point */}
        {values.map((_, i) => (
          <rect
            key={i}
            x={toX(i) - (W - PAD * 2) / (values.length - 1) / 2}
            y={0}
            width={(W - PAD * 2) / (values.length - 1)}
            height={H}
            fill="transparent"
            onMouseEnter={() => setHoverIdx(i)}
            onMouseLeave={() => setHoverIdx(null)}
          />
        ))}
      </svg>
    </div>
  );
};

const BigNumberKpiCard: React.FC<BigNumberKpiCardProps> = ({ options, rows, columns, chartType }) => {
  const lastRow = rows[rows.length - 1];
  const kpiOpts = options?.kpiOptions || {};
  const showTrend = chartType === "big_number_trend";

  // Find the metric column (last numeric column)
  let value: number | null = null;
  let label = "";
  let metricIdx = -1;

  if (lastRow) {
    for (let i = columns.length - 1; i >= 0; i--) {
      const v = lastRow[i];
      if (v !== null && v !== undefined && !isNaN(Number(v))) {
        value = Number(v);
        label = columns[i] || "";
        metricIdx = i;
        break;
      }
    }
  }

  // % change vs prior period (last two rows)
  let trend: number | null = null;
  if (rows.length >= 2 && metricIdx >= 0) {
    const prevRow = rows[rows.length - 2];
    const prev = Number(prevRow[metricIdx]);
    if (!isNaN(prev) && prev !== 0 && value !== null) {
      trend = ((value - prev) / Math.abs(prev)) * 100;
    }
  }

  // Sparkline values + labels (time/category column for tooltip)
  const timeOrCatIdx = columns.findIndex((c, i) => i !== metricIdx && (c.toLowerCase().includes('date') || c.toLowerCase().includes('time') || c.toLowerCase().includes('month') || c.toLowerCase().includes('week') || c.toLowerCase().includes('year') || c.toLowerCase().includes('period')));
  const sparkValues: number[] = showTrend && metricIdx >= 0
    ? rows.map(r => Number(r[metricIdx])).filter(v => !isNaN(v))
    : [];
  const sparkLabels: string[] = showTrend && timeOrCatIdx >= 0
    ? rows.map(r => String(r[timeOrCatIdx] ?? ''))
    : [];

  const numFmt = kpiOpts.numberFormat || "auto";
  const prefix = kpiOpts.prefix || "";
  const suffix = kpiOpts.suffix || "";

  const formatKpiValue = (v: number): string => {
    if (numFmt === "k") return `${(v / 1e3).toFixed(1)}K`;
    if (numFmt === "m") return `${(v / 1e6).toFixed(1)}M`;
    if (numFmt === "b") return `${(v / 1e9).toFixed(1)}B`;
    if (numFmt === "t") return `${(v / 1e12).toFixed(1)}T`;
    if (numFmt === "fixed") return v.toFixed(kpiOpts.decimalPlaces ?? 2);
    if (Math.abs(v) >= 1e9) return `${(v / 1e9).toFixed(1)}B`;
    if (Math.abs(v) >= 1e6) return `${(v / 1e6).toFixed(1)}M`;
    if (Math.abs(v) >= 1e4) return `${(v / 1e3).toFixed(1)}K`; // 10k+ only — ELO 1400 stays "1,400"
    return v.toLocaleString(undefined, { maximumFractionDigits: 2 });
  };

  const formatted = value === null ? "—" : `${prefix}${formatKpiValue(value)}${suffix}`;
  const trendColor = trend === null ? "var(--text-muted)" : trend >= 0 ? "var(--success)" : "var(--error)";
  const trendIcon = trend === null ? null : trend >= 0 ? "▲" : "▼";
  // Custom label overrides auto-detected column name
  const displayLabel = kpiOpts.labelText || label;

  const hasSpark = showTrend && sparkValues.length >= 2;

  return (
    <div style={{ position: "relative", height: "100%", width: "100%", overflow: "hidden", display: "flex", flexDirection: "column", containerType: "inline-size" }}>
      {/* Number + label — own zone, never overlapping the trend. The value is
          sized against this card, not the viewport: `vw` made a wide window
          grow the number past a narrow tile, and with nowrap it was clipped
          mid-digit — "901.2M" lost its M. `cqw` is the card's own width. */}
      <div style={{ flex: 1, minHeight: 0, display: "flex", flexDirection: "column", alignItems: "center", justifyContent: "center", gap: 6, padding: hasSpark ? "10px 20px 2px" : "12px 20px" }}>
        {options?.title?.text && (
          <div style={{ fontSize: 13, color: "var(--text-muted)", fontWeight: 500, textAlign: "center" }}>{options.title.text}</div>
        )}
        <div style={{ fontSize: hasSpark ? "clamp(22px, 15cqw, 46px)" : "clamp(24px, 17cqw, 56px)", fontWeight: 700, color: "var(--text-primary)", lineHeight: 1.05, letterSpacing: "-1px", whiteSpace: "nowrap", maxWidth: "100%", fontVariantNumeric: "tabular-nums" }}>{formatted}</div>
        {displayLabel && <div style={{ fontSize: 11.5, color: "var(--text-muted)", textTransform: "uppercase", letterSpacing: "0.1em", fontWeight: 600, whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis", maxWidth: "100%" }}>{displayLabel}</div>}
        {trend !== null && (
          <div style={{ fontSize: 13, color: trendColor, fontWeight: 600, display: "flex", alignItems: "center", gap: 4 }}>
            <span>{trendIcon}</span>
            <span>{Math.abs(trend).toFixed(1)}% vs prior period</span>
          </div>
        )}
      </div>
      {/* Trend band — separate zone at the bottom, no overlap with the text */}
      {hasSpark && (
        <div style={{ height: "42%", minHeight: 54, flexShrink: 0, pointerEvents: "none" }}>
          <SparkLine values={sparkValues} color={trendColor} fill />
        </div>
      )}
    </div>
  );
};

interface TableRendererProps {
  rows: (string | number | null)[][];
  columns: string[];
  isPivot?: boolean;
  advancedOptions?: any;
}

// Interpolate between two hex colors by ratio 0–1
function lerpColor(a: string, b: string, t: number): string {
  const parse = (h: string) => [parseInt(h.slice(1,3),16), parseInt(h.slice(3,5),16), parseInt(h.slice(5,7),16)];
  const [ar,ag,ab] = parse(a);
  const [br,bg,bb] = parse(b);
  const r = Math.round(ar + (br-ar)*t);
  const g = Math.round(ag + (bg-ag)*t);
  const bl = Math.round(ab + (bb-ab)*t);
  return `rgb(${r},${g},${bl})`;
}

const TableRenderer: React.FC<TableRendererProps> = ({ rows, columns, isPivot, advancedOptions }) => {
  const [sortCol, setSortCol] = React.useState<number | null>(null);
  const [sortDir, setSortDir] = React.useState<"asc" | "desc">("asc");
  const [search, setSearch] = React.useState("");
  const [page, setPage] = React.useState(0);
  const ctOpts = advancedOptions?.chartTypeOptions || {};
  const pageSize: number = ctOpts.tablePageSize ?? 25;
  const condFmt: boolean = ctOpts.tableCondFmt ?? false;
  const condFmtLow: string = ctOpts.tableCondFmtLow ?? "#fee2e2";
  const condFmtHigh: string = ctOpts.tableCondFmtHigh ?? "#dcfce7";

  const handleSort = (idx: number) => {
    if (sortCol === idx) {
      setSortDir((d) => (d === "asc" ? "desc" : "asc"));
    } else {
      setSortCol(idx);
      setSortDir("asc");
      setPage(0);
    }
  };

  // Pivot transform
  let baseRows = rows;
  let baseCols = columns;
  if (isPivot && columns.length >= 3) {
    const dimCol = columns[0];
    const pivotCats = [...new Set(rows.map((r) => String(r[1] ?? "")))];
    const pivotDims = [...new Set(rows.map((r) => String(r[0] ?? "")))];
    const pivotMap = new Map<string, Map<string, string | number | null>>();
    rows.forEach((r) => {
      const dim = String(r[0] ?? "");
      const cat = String(r[1] ?? "");
      if (!pivotMap.has(dim)) pivotMap.set(dim, new Map());
      pivotMap.get(dim)!.set(cat, r[2]);
    });
    baseCols = [dimCol, ...pivotCats];
    baseRows = pivotDims.map((dim) => {
      const row: (string | number | null)[] = [dim];
      pivotCats.forEach((cat) => row.push(pivotMap.get(dim)?.get(cat) ?? null));
      return row;
    });
  }

  // Search filter
  const searchLower = search.toLowerCase();
  const filtered = searchLower
    ? baseRows.filter(r => r.some(c => String(c ?? "").toLowerCase().includes(searchLower)))
    : baseRows;

  // Sort
  let sorted = [...filtered];
  if (sortCol !== null) {
    sorted.sort((a, b) => {
      const av = a[sortCol], bv = b[sortCol];
      const an = Number(av), bn = Number(bv);
      const cmp = !isNaN(an) && !isNaN(bn) ? an - bn : String(av ?? "").localeCompare(String(bv ?? ""));
      return sortDir === "asc" ? cmp : -cmp;
    });
  }

  // Pagination
  const totalPages = Math.max(1, Math.ceil(sorted.length / pageSize));
  const safePage = Math.min(page, totalPages - 1);
  const pageRows = sorted.slice(safePage * pageSize, (safePage + 1) * pageSize);

  // Conditional formatting: per-column min/max for numeric columns
  const colStats = React.useMemo(() => {
    return baseCols.map((_, ci) => {
      const vals = baseRows.map(r => Number(r[ci])).filter(v => !isNaN(v));
      if (!vals.length) return null;
      return { min: Math.min(...vals), max: Math.max(...vals) };
    });
  }, [baseRows, baseCols]);

  const isNumeric = (v: string | number | null) => v !== null && v !== "" && !isNaN(Number(v));

  return (
    <div style={{ display: "flex", flexDirection: "column", width: "100%", height: "100%" }}>
      {/* Search bar */}
      <div style={{ padding: "6px 8px", borderBottom: "1px solid var(--border)", flexShrink: 0 }}>
        <input
          type="text"
          placeholder="Search…"
          value={search}
          onChange={e => { setSearch(e.target.value); setPage(0); }}
          style={{
            width: "100%", boxSizing: "border-box",
            padding: "4px 8px", fontSize: 12,
            border: "1px solid var(--border)", borderRadius: 5,
            outline: "none", color: "var(--text-primary)",
            background: "var(--bg-surface)",
            fontFamily: "Inter, -apple-system, sans-serif",
          }}
        />
      </div>

      {/* Table */}
      <div style={{ flex: 1, overflow: "auto" }}>
        <table style={{ width: "100%", borderCollapse: "collapse", fontSize: 12, tableLayout: "auto" }}>
          <thead>
            <tr>
              {baseCols.map((col, i) => (
                <th
                  key={i}
                  onClick={() => handleSort(i)}
                  style={{
                    padding: "6px 10px",
                    background: "var(--bg-hover)",
                    borderBottom: "2px solid var(--border)",
                    textAlign: "left",
                    fontWeight: 600,
                    color: "var(--text-secondary)",
                    whiteSpace: "nowrap",
                    cursor: "pointer",
                    userSelect: "none",
                    position: "sticky",
                    top: 0,
                    zIndex: 1,
                  }}
                >
                  {col.split(".").pop() ?? col}
                  {sortCol === i ? (sortDir === "asc" ? " ▲" : " ▼") : ""}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {pageRows.map((row, ri) => (
              <tr key={ri} style={{ background: ri % 2 === 0 ? "var(--bg-surface)" : "var(--bg-hover)" }}>
                {row.map((cell, ci) => {
                  const numeric = isNumeric(cell);
                  let bg: string | undefined;
                  if (condFmt && numeric && colStats[ci]) {
                    const { min, max } = colStats[ci]!;
                    const t = max === min ? 0.5 : (Number(cell) - min) / (max - min);
                    bg = lerpColor(condFmtLow, condFmtHigh, t);
                  }
                  return (
                    <td
                      key={ci}
                      style={{
                        padding: "5px 10px",
                        borderBottom: "1px solid var(--border)",
                        textAlign: numeric ? "right" : "left",
                        color: "var(--text-primary)",
                        whiteSpace: "nowrap",
                        fontVariantNumeric: "tabular-nums",
                        background: bg,
                      }}
                    >
                      {cell === null || cell === undefined ? (
                        <span style={{ color: "var(--text-faint)" }}>null</span>
                      ) : numeric ? (
                        Number(cell).toLocaleString()
                      ) : (
                        String(cell)
                      )}
                    </td>
                  );
                })}
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      {/* Pagination */}
      <div style={{
        display: "flex", alignItems: "center", justifyContent: "space-between",
        padding: "5px 10px", borderTop: "1px solid var(--border)", flexShrink: 0,
        fontSize: 11, color: "var(--text-muted)",
      }}>
        <span>{filtered.length} row{filtered.length !== 1 ? "s" : ""}{search ? ` (filtered from ${baseRows.length})` : ""}</span>
        <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
          <button
            onClick={() => setPage(p => Math.max(0, p - 1))}
            disabled={safePage === 0}
            style={{ padding: "2px 7px", borderRadius: 4, border: "1px solid var(--border)", background: "var(--bg-surface)", color: "var(--text-secondary)", cursor: safePage === 0 ? "default" : "pointer", opacity: safePage === 0 ? 0.4 : 1 }}
          >‹</button>
          <span>Page {safePage + 1} of {totalPages}</span>
          <button
            onClick={() => setPage(p => Math.min(totalPages - 1, p + 1))}
            disabled={safePage >= totalPages - 1}
            style={{ padding: "2px 7px", borderRadius: 4, border: "1px solid var(--border)", background: "var(--bg-surface)", color: "var(--text-secondary)", cursor: safePage >= totalPages - 1 ? "default" : "pointer", opacity: safePage >= totalPages - 1 ? 0.4 : 1 }}
          >›</button>
        </div>
      </div>
    </div>
  );
};

// Module-level GeoJSON cache (per region) so we only fetch once per page load
const geoCache: Record<string, any> = {};
const geoFetching: Record<string, Promise<any>> = {};

// Region config: which GeoJSON + ECharts map name + how to normalise the join key.
const MAP_REGIONS: Record<string, { url: string; mapName: string; normalize: (s: string) => string }> = {
  world: { url: "/geo/world.json", mapName: "world", normalize: (s) => normaliseCountryName(s) },
  usa:   { url: "/geo/usa.json",   mapName: "USA",   normalize: (s) => normaliseUsState(s) },
  nyc:   { url: "/geo/nyc.json",   mapName: "NYC",   normalize: (s) => normaliseNycBorough(s) },
};

// Elegant single-family sequential (light sky → deep ocean blue). Tasteful and
// truthful for tiered choropleths — not a loud rainbow.
const MAP_DEFAULT_COLORS = ["#eff6ff", "#bfdbfe", "#7dd3fc", "#38bdf8", "#0ea5e9", "#0369a1"];

// ── Auto-fit helpers ────────────────────────────────────────────────────────
// Bounding box [minLng, minLat, maxLng, maxLat] of a GeoJSON feature's coords.
function featureBbox(f: any): [number, number, number, number] | null {
  const g = f?.geometry;
  if (!g?.coordinates) return null;
  let minX = Infinity, minY = Infinity, maxX = -Infinity, maxY = -Infinity;
  const scan = (c: any) => {
    if (typeof c[0] === "number" && typeof c[1] === "number") {
      if (c[0] < minX) minX = c[0]; if (c[0] > maxX) maxX = c[0];
      if (c[1] < minY) minY = c[1]; if (c[1] > maxY) maxY = c[1];
    } else if (Array.isArray(c)) {
      for (const p of c) scan(p);
    }
  };
  scan(g.coordinates);
  return isFinite(minX) ? [minX, minY, maxX, maxY] : null;
}

// Center + zoom that frames just the regions present in the data. Zoom is the
// ratio of the full map's span to the data's span (so US-only data zooms into
// the US), padded and clamped to the map's scaleLimit.
function computeAutoFit(features: any[], dataNames: Set<string>): { center: [number, number] | null; zoom: number } {
  const union = (a: number[] | null, b: number[] | null) =>
    !a ? b : !b ? a : [Math.min(a[0], b[0]), Math.min(a[1], b[1]), Math.max(a[2], b[2]), Math.max(a[3], b[3])];
  let full: number[] | null = null, data: number[] | null = null;
  for (const f of features) {
    const bb = featureBbox(f);
    if (!bb) continue;
    full = union(full, bb);
    if (dataNames.has(f?.properties?.name)) data = union(data, bb);
  }
  const box = data || full;
  if (!box) return { center: null, zoom: 1 };
  const center: [number, number] = [(box[0] + box[2]) / 2, (box[1] + box[3]) / 2];
  let zoom = 1;
  if (full && data) {
    const fullW = full[2] - full[0], fullH = full[3] - full[1];
    const dataW = Math.max(data[2] - data[0], 1e-3), dataH = Math.max(data[3] - data[1], 1e-3);
    zoom = Math.min(fullW / dataW, fullH / dataH) * 0.82; // pad so it isn't edge-to-edge
    zoom = Math.max(1, Math.min(zoom, 12));
  }
  return { center, zoom };
}

// Padding kept between the tile edge and the map, and the column reserved for
// the tier legend when the tile is wide enough to hold it beside the map.
const MAP_PAD = 10;
const MAP_LEGEND_WIDTH = 96;

// A canvas cannot read CSS custom properties, so the map's own fills are
// resolved per theme here — the same reason utils/echartsTheme exists, which
// supplies the text, border and tooltip tones used alongside these.
const MAP_TONES = {
  light: { noData: "#eef2f7", ocean: "#e4ecf5", border: "#ffffff", globeBorder: "#c3cfdd", highlight: "#2d7dd2" },
  dark: { noData: "#26262b", ocean: "#1a2130", border: "rgba(255,255,255,0.12)", globeBorder: "rgba(255,255,255,0.22)", highlight: "#7cc0f5" },
} as const;

// Bounding box of each region's raw geometry, cached per region. ECharts lays a
// geo coordinate system out at this box's aspect, so it is also the input the
// fit needs, and its centre is the map's default framing.
const geoBoxCache: Record<string, number[]> = {};

function regionBox(region: string, features: any[]): number[] {
  const cached = geoBoxCache[region];
  if (cached) return cached;
  let box: number[] | null = null;
  for (const f of features) {
    const bb = featureBbox(f);
    if (!bb) continue;
    box = box
      ? [Math.min(box[0], bb[0]), Math.min(box[1], bb[1]), Math.max(box[2], bb[2]), Math.max(box[3], bb[3])]
      : [...bb];
  }
  if (!box) return [-180, -90, 180, 90];
  geoBoxCache[region] = box;
  return box;
}

const WorldMapRenderer: React.FC<{
  rows: (string | number | null)[][];
  columns: string[];
  advancedOptions?: any;
  onCrossFilter?: (value: string) => void;
  /** The server returned fewer rows than the query matched. */
  truncated?: boolean;
  /** `bubble` plots points over the land instead of colouring regions. */
  plot?: "choropleth" | "bubble" | "flow";
}> = ({ rows, columns, advancedOptions, onCrossFilter, truncated, plot = "choropleth" }) => {
  const [ready, setReady] = React.useState(false);
  const [error, setError] = React.useState<string | null>(null);
  const [loadAttempt, setLoadAttempt] = React.useState(0);
  const eRef = React.useRef<any>(null);
  const hostRef = React.useRef<HTMLDivElement>(null);
  const { theme: mapTheme } = useTheme();
  const mapIsDark = mapTheme === "dark";
  const tones = mapIsDark ? MAP_TONES.dark : MAP_TONES.light;
  const chartTone = chartTones(mapIsDark);

  const ctOpts = advancedOptions?.chartTypeOptions || {};
  const region = ["usa", "nyc"].includes(ctOpts.mapRegion) ? ctOpts.mapRegion : "world";
  const REGION = MAP_REGIONS[region];
  // The author-selected 3-D globe (echarts-gl) only applies to the world map.
  const isGlobe = ctOpts.mapStyle === "globe" && region === "world";

  // ── Container measurement ──────────────────────────────────────────────────
  // Every size decision below is made from the chart's own box, never from the
  // viewport: one dashboard renders this tile at a dozen different widths.
  const [box, setBox] = React.useState<{ width: number; height: number }>({ width: 0, height: 0 });
  React.useEffect(() => {
    const host = hostRef.current;
    if (!host) return;
    const measure = () => {
      const rect = host.getBoundingClientRect();
      setBox((prev) =>
        Math.abs(prev.width - rect.width) < 0.5 && Math.abs(prev.height - rect.height) < 0.5
          ? prev
          : { width: rect.width, height: rect.height },
      );
    };
    const ro = new ResizeObserver(measure);
    ro.observe(host);
    measure();
    return () => ro.disconnect();
  }, []);

  // ── Projection mode ────────────────────────────────────────────────────────
  const canProject = region === "world" && !isGlobe;
  const [mode, setMode] = React.useState<MapProjectionMode>("flat");
  React.useEffect(() => {
    if (!canProject) {
      setMode("flat");
      return;
    }
    setMode((prev) => nextProjectionMode(prev, box));
  }, [canProject, box]);

  // ── Geo source ─────────────────────────────────────────────────────────────
  React.useEffect(() => {
    setReady(false);
    setError(null);
    const load = async () => {
      try {
        if (!geoCache[region]) {
          if (!geoFetching[region]) {
            geoFetching[region] = fetch(REGION.url)
              .then(r => {
                // Unchecked, a 404 or an HTML error page reached `json()` and
                // surfaced as a parse error, which reads as corrupt map data
                // rather than absent map data.
                if (!r.ok) {
                  throw new Error(`${REGION.url} answered ${r.status}`);
                }
                return r.json();
              })
              .then(data => {
                // echarts-gl 2.0.9 has several null-safety bugs in its mesh builder:
                // 1. Crashes on non-Polygon/MultiPolygon geometry types
                // 2. Crashes if any coordinate ring contains null/undefined points
                //    (dataToPoint(undefined) → undefined[0] crash)
                // Sanitise strictly: only keep features with fully-valid coordinate rings.
                const isValidPt = (pt: any) =>
                  Array.isArray(pt) && pt.length >= 2
                  && typeof pt[0] === "number" && isFinite(pt[0])
                  && typeof pt[1] === "number" && isFinite(pt[1]);
                const isValidRing = (ring: any) =>
                  Array.isArray(ring) && ring.length >= 4 && ring.every(isValidPt);
                const isValidPolygon = (coords: any) =>
                  Array.isArray(coords) && coords.length > 0 && coords.every(isValidRing);
                const isValidMultiPolygon = (coords: any) =>
                  Array.isArray(coords) && coords.length > 0 && coords.every(isValidPolygon);

                geoCache[region] = {
                  ...data,
                  features: (data.features ?? []).filter((f: any) => {
                    const g = f?.geometry;
                    if (!g) return false;
                    if (g.type === "Polygon") return isValidPolygon(g.coordinates);
                    if (g.type === "MultiPolygon") return isValidMultiPolygon(g.coordinates);
                    return false;
                  }),
                };
                return geoCache[region];
              });
          }
          await geoFetching[region];
        }
        if (!isGlobe) {
          // Flat map: register map on the main echarts instance
          const echarts = await import("echarts");
          echarts.registerMap(REGION.mapName, geoCache[region]);
        }
        setReady(true);
      } catch (e) {
        // A rejected fetch is cached in geoFetching; clear it so the Retry
        // action below really performs a new request rather than returning the
        // same rejected promise forever.
        delete geoFetching[region];
        setError(`Unable to load the ${region} map data`);
      }
    };
    load();
  }, [isGlobe, region, loadAttempt]);

  // ── The join key ───────────────────────────────────────────────────────────
  // ECharts matches a series datum to a map feature by exact name, so a value
  // has to arrive spelled the way the GeoJSON spells it. The alias tables
  // handle codes and variants; the casing comes from the loaded features
  // themselves, because an alias table only canonicalises what it recognises
  // -- "zambia" was passing straight through and never meeting "Zambia" --
  // and a hand-kept list of every canonical spelling would drift from the
  // GeoJSON the moment either changed.
  const featureNames = React.useMemo(() => {
    const byLower = new Map<string, string>();
    for (const f of (geoCache[region]?.features || [])) {
      const name = String(f?.properties?.name ?? "").trim();
      if (name) byLower.set(name.toLowerCase(), name);
    }
    return byLower;
    // `geoCache` is a module-level store the loader above fills, so there is no
    // reactive value to depend on -- `ready` and `loadAttempt` are the signals
    // that it has been filled, which is why the lint rule reads them as
    // unnecessary and they have to stay.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [ready, region, loadAttempt]);

  /**
   * The centre of each map feature, by lower-cased name.
   *
   * A bubble map needs a point, and the common result has a place name rather
   * than coordinates. The bounding-box centre of the matching feature is close
   * enough to put a dot on a country or a state, and it costs nothing: the
   * GeoJSON is already loaded for the land underneath.
   */
  const featureCentres = React.useMemo(() => {
    const centres = new Map<string, [number, number]>();
    for (const feature of (geoCache[region]?.features || [])) {
      const name = String(feature?.properties?.name ?? "").trim();
      if (!name) continue;
      const box = featureBbox(feature);
      if (!box) continue;
      centres.set(name.toLowerCase(), [(box[0] + box[2]) / 2, (box[1] + box[3]) / 2]);
    }
    return centres;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [ready, region, loadAttempt]);

  /**
   * Which columns, if any, carry coordinates.
   *
   * Explicit latitude and longitude beat a centroid every time -- a centroid
   * can only ever be the middle of a country -- so they are looked for first,
   * by name, and only numeric columns qualify so a column called "latitude_band"
   * holding text cannot be mistaken for one.
   */
  const coordColumns = React.useMemo(() => {
    const index = (patterns: RegExp) => columns.findIndex((name, i) => {
      const leaf = String(name).split(".").pop() || "";
      return patterns.test(leaf.toLowerCase())
        && rows.some((row) => row[i] !== null && row[i] !== "" && !isNaN(Number(row[i])));
    });
    const lat = index(/^(lat|latitude|y)$/);
    const lng = index(/^(lng|lon|long|longitude|x)$/);
    return lat >= 0 && lng >= 0 ? { lat, lng } : null;
  }, [columns, rows]);

  /**
   * Two coordinate pairs, for a flow whose data carries positions.
   *
   * A flow needs an origin and a destination, so one pair is not enough. Names
   * are matched on the prefix a warehouse actually uses -- `pickup_lat` /
   * `dropoff_lat`, `origin_lng` / `dest_lng`, `start_` / `end_` -- and only
   * numeric columns qualify, the same rule the single-point detector follows.
   */
  const flowCoordColumns = React.useMemo(() => {
    const numeric = (i: number) =>
      rows.some((row) => row[i] !== null && row[i] !== "" && !isNaN(Number(row[i])));
    const find = (side: RegExp, axis: RegExp) => columns.findIndex((name, i) => {
      const leaf = (String(name).split(".").pop() || "").toLowerCase();
      return side.test(leaf) && axis.test(leaf) && numeric(i);
    });
    const origin = /^(pickup|origin|from|start|src|source)/;
    const target = /^(dropoff|destination|dest|to|end|target)/;
    const lat = /(lat|latitude)$/;
    const lng = /(lng|lon|long|longitude)$/;
    const fromLat = find(origin, lat);
    const fromLng = find(origin, lng);
    const toLat = find(target, lat);
    const toLng = find(target, lng);
    return fromLat >= 0 && fromLng >= 0 && toLat >= 0 && toLng >= 0
      ? { fromLat, fromLng, toLat, toLng }
      : null;
  }, [columns, rows]);

  const joinKey = React.useCallback((raw: unknown): string => {
    const aliased = REGION.normalize(String(raw ?? "").trim());
    return featureNames.get(aliased.toLowerCase()) ?? aliased;
  }, [REGION, featureNames]);

  // ── Data framing ───────────────────────────────────────────────────────────
  // Frame the map on the regions that actually carry data: US-only data zooms
  // the flat map into the US and turns the globe towards North America. Keyed
  // by a signature so interactive roam isn't clobbered on every re-render.
  const [dataFit, setDataFit] = React.useState<{ center: [number, number] | null; zoom: number } | null>(null);
  const fitSigRef = React.useRef<string>("");
  React.useEffect(() => {
    if (isGlobe || !ready || !rows.length || columns.length < 2) return;
    const feats = geoCache[region]?.features || [];
    if (!feats.length) return;
    const nameIdx = columns.findIndex((_, i) => rows.some(r => isNaN(Number(r[i]))));
    if (nameIdx < 0) return;
    // Framed through the join key for the same reason the series is: a result
    // of state codes matched no feature here either, so the map opened on the
    // whole country instead of on the data.
    const dataNames = new Set(rows.map(r => joinKey(r[nameIdx])).filter(Boolean));
    const sig = `${region}|${rows.length}|${[...dataNames].slice(0, 3).join(",")}`;
    if (fitSigRef.current === sig) return;   // already fitted this dataset
    fitSigRef.current = sig;
    setDataFit(computeAutoFit(feats, dataNames));
  }, [ready, isGlobe, region, rows, columns, joinKey]);

  // Interactive pan/zoom, held per projection: the two projections express
  // `center` in different spaces, so a change of projection starts from the fit.
  const [roamView, setRoamView] = React.useState<{ zoom: number; center: number[] | null } | null>(null);
  const roamTimer = React.useRef<any>(null);
  React.useEffect(() => { setRoamView(null); }, [mode, dataFit]);

  // ── Globe orientation ──────────────────────────────────────────────────────
  // The hemisphere the globe faces, rounded to whole degrees so a small change
  // in the data doesn't re-register the map, and kept off the poles — a polar
  // view pushes the populated world out to the rim.
  const orientation = React.useMemo(() => {
    const centre = dataFit?.center;
    const lng = centre ? Math.round(centre[0]) : 0;
    const lat = centre ? Math.max(-55, Math.min(55, Math.round(centre[1]))) : 20;
    return { lng, lat, key: `${lng}:${lat}` };
  }, [dataFit]);

  // The orientation that is actually registered: the option never names a map
  // before that map exists.
  const [globeOrientation, setGlobeOrientation] = React.useState<{ lng: number; lat: number } | null>(null);
  React.useEffect(() => {
    if (!canProject || !ready) return;
    let cancelled = false;
    (async () => {
      const echarts = await import("echarts");
      const world = geoCache["world"];
      if (cancelled || !world) return;
      echarts.registerMap(GLOBE_MAP_NAME, buildGlobeGeoJson(world, orientation.lng, orientation.lat));
      setGlobeOrientation({ lng: orientation.lng, lat: orientation.lat });
    })();
    return () => { cancelled = true; };
  }, [canProject, ready, orientation]);

  const projection = React.useMemo(
    () => (globeOrientation ? createOrthographicProjection(globeOrientation.lng, globeOrientation.lat) : null),
    [globeOrientation],
  );
  const useProjection = mode === "globe" && canProject && !!projection;

  // A successful GeoJSON load can still produce a blank map when the query's
  // first text column contains values that do not exist in the selected
  // geography (for example country names for a US map). Surface that as a
  // useful state instead of rendering an apparently broken canvas.
  /// Why a map cannot be drawn, or how much of it can.
  ///
  /// This was a boolean, so a column holding no geography, a column holding
  /// only nulls, and a column whose values simply do not match this map all
  /// ended at the same sentence. They need different actions: change the
  /// column, look at the query, or change the map region.
  const geoDiagnosis = React.useMemo((): {
    kind: "ok" | "no-geographic-column" | "all-null" | "no-match";
    matched: number;
    unmatched: number;
    sample: string[];
  } | null => {
    if (!ready || !rows.length || columns.length < 2) return null;
    const nameIdx = columns.findIndex((_, i) => rows.some(r => isNaN(Number(r[i]))));
    if (nameIdx < 0) {
      // A bubble map with latitude and longitude needs no place name, so
      // demanding one would refuse a result that draws perfectly.
      if ((plot === "bubble" && coordColumns) || (plot === "flow" && flowCoordColumns)) {
        return { kind: "ok", matched: rows.length, unmatched: 0, sample: [] };
      }
      return { kind: "no-geographic-column", matched: 0, unmatched: 0, sample: [] };
    }
    if ((plot === "bubble" && coordColumns) || (plot === "flow" && flowCoordColumns)) {
      // Coordinates are the join; a name that matches no feature is still a
      // point, so there is nothing unmatched to report.
      return { kind: "ok", matched: rows.length, unmatched: 0, sample: [] };
    }

    const present = rows
      .map((r) => String(r[nameIdx] ?? "").trim())
      .filter((value) => value.length > 0);
    if (!present.length) {
      return { kind: "all-null", matched: 0, unmatched: rows.length, sample: [] };
    }

    const names = new Set(featureNames.values());
    const unmatched: string[] = [];
    let matched = 0;
    for (const value of present) {
      if (names.has(joinKey(value))) matched += 1;
      else if (unmatched.length < 3 && !unmatched.includes(value)) unmatched.push(value);
    }
    const missed = present.length - matched;
    if (matched === 0) {
      return { kind: "no-match", matched: 0, unmatched: missed, sample: unmatched };
    }
    // Partly matched still draws. The count is reported because the rows that
    // did not match are simply absent from the map, so a result that matched
    // a fifth of its rows looks complete.
    return { kind: "ok", matched, unmatched: missed, sample: unmatched };
  }, [ready, rows, columns, featureNames, joinKey, plot, coordColumns, flowCoordColumns]);

  const option = React.useMemo(() => {
    if (!ready || !rows.length || columns.length < 2) return null;
    if (!box.width || !box.height) return null;

    const colorScheme: string[] = advancedOptions?.color?.length ? advancedOptions.color : MAP_DEFAULT_COLORS;
    const showRoam: boolean = ctOpts.mapRoam !== false;
    const showLabels: boolean = ctOpts.mapShowLabels === true;
    const numFmt: string = ctOpts.mapNumberFormat || "none";

    const fmtVal = (v: number): string => {
      if (numFmt === "k") return `${(v / 1e3).toFixed(1)}K`;
      if (numFmt === "m") return `${(v / 1e6).toFixed(1)}M`;
      if (numFmt === "b") return `${(v / 1e9).toFixed(1)}B`;
      if (numFmt === "t") return `${(v / 1e12).toFixed(1)}T`;
      // Default: auto-abbreviate large numbers so map labels/tooltips stay readable.
      const a = Math.abs(v);
      if (a >= 1e12) return `${(v / 1e12).toFixed(1)}T`;
      if (a >= 1e9) return `${(v / 1e9).toFixed(1)}B`;
      if (a >= 1e6) return `${(v / 1e6).toFixed(1)}M`;
      if (a >= 1e4) return `${(v / 1e3).toFixed(1)}K`; // 10k+ only
      return v.toLocaleString(undefined, { maximumFractionDigits: 2 });
    };

    // Heuristic: first non-numeric col = country name, last numeric col = value
    const nameIdx = columns.findIndex((_, i) => rows.some(r => isNaN(Number(r[i]))));
    const valIdx = columns.length - 1 === nameIdx ? columns.length - 2 : columns.length - 1;
    if (nameIdx < 0 || valIdx < 0) return null;

    const data = rows
      .map(r => ({ name: joinKey(r[nameIdx]), value: Number(r[valIdx] ?? 0) }))
      .filter(d => d.name && !isNaN(d.value));

    const values = data.map(d => d.value);
    // Build log-decade tiers (…, 100K–1M, 1M–10M, 10M+). A linear scale on this
    // hugely-skewed data paints almost everything one colour AND a percentile cap
    // over-paints the top tier — both mislead. Tiered log buckets are colourful
    // *and* truthful: each order of magnitude gets its own hue.
    const positive = values.filter((v) => v > 0);
    const hiV = positive.length ? Math.max(...positive) : 1;
    const loV = positive.length ? Math.min(...positive) : 1;
    let edges: number[] = [];
    if (hiV <= 1000) {
      // Small-range metric (rates, %, per-capita) — linear tiers read far better
      // than log decades (which would collapse 0–90% into 1–2 buckets).
      const n = 5;
      const round = (v: number) => (hiV >= 20 ? Math.round(v) : Math.round(v * 10) / 10);
      for (let k = 0; k <= n; k++) edges.push(round(loV + (hiV - loV) * (k / n)));
      edges = Array.from(new Set(edges));
    } else {
      // Heavily-skewed counts — log-decade tiers (…,100K–1M,1M–10M,10M+): each order
      // of magnitude gets its own hue, colourful *and* truthful.
      const startExp = Math.max(0, Math.floor(Math.log10(Math.max(loV, 1))));
      const endExp = Math.ceil(Math.log10(Math.max(hiV, 10)));
      for (let e = startExp; e <= endExp; e++) edges.push(Math.pow(10, e));
      while (edges.length > 7) edges = edges.filter((_, idx) => idx % 2 === 0 || idx === edges.length - 1);
    }
    const nPieces = Math.max(1, edges.length - 1);
    const sampleColor = (k: number) => {
      const scheme = colorScheme.length >= 2 ? colorScheme : MAP_DEFAULT_COLORS;
      const pos = nPieces === 1 ? 0 : (k / (nPieces - 1)) * (scheme.length - 1);
      const lo = Math.floor(pos), hi = Math.min(scheme.length - 1, lo + 1);
      return lerpColor(scheme[lo], scheme[hi], pos - lo);
    };
    // Adaptive K/M/B for legend tiers (so sub-million tiers don't all read "0.0M").
    const autoNum = (v: number): string => {
      if (v >= 1e9) return `${+(v / 1e9).toFixed(v % 1e9 ? 1 : 0)}B`;
      if (v >= 1e6) return `${+(v / 1e6).toFixed(v % 1e6 ? 1 : 0)}M`;
      if (v >= 1e3) return `${+(v / 1e3).toFixed(v % 1e3 ? 1 : 0)}K`;
      return `${v}`;
    };
    const pieces = Array.from({ length: nPieces }, (_, k) => {
      const lo = edges[k];
      const hi = k === nPieces - 1 ? undefined : edges[k + 1];
      return {
        gte: lo, ...(hi !== undefined ? { lt: hi } : {}),
        color: sampleColor(k),
        label: hi !== undefined ? `${autoNum(lo)} – ${autoNum(hi)}` : `${autoNum(lo)}+`,
      };
    }).reverse(); // largest tier on top of the legend

    const hasTitle = Boolean(advancedOptions?.title?.text);
    const titleOpt = hasTitle
      ? {
          title: {
            text: advancedOptions.title.text, left: "center", top: 5,
            textStyle: {
              fontSize: Number(advancedOptions.titleSize) || 20,
              fontFamily: advancedOptions.titleFont || "Inter, -apple-system, sans-serif",
              color: advancedOptions.titleColor || chartTone.text,
            },
          },
        }
      : {};

    // ── Fit ──────────────────────────────────────────────────────────────────
    // An explicit pixel size and centre taken from the measured box, so the map
    // is as large as the tile allows and never larger. Under a projection
    // ECharts pins aspectScale to 1, and the sphere ring makes the projected
    // extent the unit square, so the globe is a disc exactly `layoutSize` wide.
    const regionBounds = regionBox(region, geoCache[region]?.features || []);
    const aspect = useProjection
      ? 1
      : ((regionBounds[2] - regionBounds[0]) / Math.max(1e-6, regionBounds[3] - regionBounds[1])) * 0.9;
    const fit = fitGeoLayout({
      width: box.width,
      height: box.height,
      aspect,
      padTop: hasTitle ? 30 : MAP_PAD,
      pad: MAP_PAD,
      legendWidth: MAP_LEGEND_WIDTH,
      legendHeight: nPieces * 15 + 10,
    });

    // Data labels: base count (density slider) auto-expands as the user zooms in
    // — zoom 1 shows the top few; zooming reveals progressively more regions.
    // The globe only ever shows one hemisphere, so it starts with fewer.
    const zoom = roamView?.zoom ?? (useProjection ? 1 : dataFit?.zoom ?? (Number(ctOpts.mapZoom) || 1));
    const baseTopN = ctOpts.mapLabelTopN ?? 8;
    const effTopN = Math.round(
      (useProjection ? Math.min(baseTopN, 5) : baseTopN) * Math.min(6, Math.max(1, zoom)),
    );
    const labelThreshold = [...values].sort((a, b) => b - a)[Math.min(effTopN - 1, values.length - 1)] ?? Infinity;
    // The sphere is a region of the globe's map, not a place — it must never
    // label, tooltip or cross-filter.
    const regionName = (p: any): string => (p.name === GLOBE_SPHERE_REGION ? "" : String(p.name ?? ""));
    // White text + dark outline (halo) so labels read on ANY region fill colour
    // — a choropleth has light and dark tiers, so a single fixed colour never works.
    const dataLabel = {
      show: true,
      fontSize: useProjection ? 10 : 9,
      color: "#ffffff",
      textBorderColor: "rgba(0,0,0,0.8)",
      textBorderWidth: 2.5,
      formatter: (p: any) => {
        const v = Number(p.value);
        const name = regionName(p);
        return name && !isNaN(v) && v >= labelThreshold ? `${name}\n${fmtVal(v)}` : "";
      },
    };

    // Piecewise (tiered) legend — accurate for skewed data and reads cleanly.
    const legend = {
      type: "piecewise",
      pieces,
      itemWidth: 13, itemHeight: 11, itemGap: 4,
      textStyle: { fontSize: 10.5, color: chartTone.muted, fontFamily: "Inter, -apple-system, sans-serif" },
    };

    const tooltipStyle = {
      trigger: "item",
      appendToBody: true,
      backgroundColor: chartTone.tooltipBg,
      borderColor: chartTone.border,
      borderWidth: 1,
      padding: [10, 14],
      textStyle: { color: chartTone.text, fontSize: 12, fontFamily: "Inter, -apple-system, sans-serif" },
      extraCssText: "box-shadow: 0 8px 24px rgba(0,0,0,0.12); border-radius: 8px;",
      formatter: (p: any) => {
        const name = regionName(p);
        if (!name) return "";
        const v = Number(p.value);
        return `<b>${name}</b><br/>${p.value != null && !isNaN(v) ? fmtVal(v) : "—"}`;
      },
    };

    if (isGlobe) {
      return {
        ...titleOpt,
        backgroundColor: "#0d1117",
        tooltip: tooltipStyle,
        visualMap: { ...legend, left: "left", bottom: 20, itemWidth: 14, itemHeight: 12 },
        globe: {
          baseTexture: "#0c1e35",
          shading: "lambert",
          light: {
            ambient: { intensity: 0.6 },
            main: { intensity: 1.2, shadow: false },
          },
          atmosphere: {
            show: true,
          },
          viewControl: {
            autoRotate: false,
            distance: 160,
            minDistance: 80,
            maxDistance: 320,
            rotateSensitivity: 1,
            zoomSensitivity: 1,
            panSensitivity: 0,
          },
          itemStyle: {
            borderWidth: 0,
          },
          regionQuery: {},
        },
        series: [{
          type: "map3D",
          coordinateSystem: "globe",
          map: "world",
          data,
          shading: "lambert",
          emphasis: {
            label: { show: true, textStyle: { color: "#fff", fontSize: 11, fontFamily: "Inter, sans-serif" } },
            itemStyle: { color: "#fbbf24" },
          },
          itemStyle: {
            borderWidth: 0.4,
            borderColor: "rgba(255,255,255,0.15)",
          },
          label: {
            show: showLabels,
            textStyle: { color: "#fff", fontSize: 9, fontFamily: "Inter, sans-serif" },
          },
        }],
      };
    }

    // One 2-D series whose every projection-dependent key is set explicitly:
    // ECharts merges successive options, so a key left out of one projection
    // would survive from the other.
    const centre: number[] = roamView?.center
      ?? (useProjection
        ? [0, 0]
        : dataFit?.center
          ?? ctOpts.mapCenter
          ?? [(regionBounds[0] + regionBounds[2]) / 2, (regionBounds[1] + regionBounds[3]) / 2]);

    if (plot === "flow") {
      // Two place references per row rather than one. They resolve the same two
      // ways a bubble does, so the ordinary `origin, destination, count` result
      // works with no coordinate columns: the centroids come from the GeoJSON
      // already loaded for the land underneath.
      const place = (raw: unknown): [number, number] | null => {
        const name = joinKey(raw);
        if (!name) return null;
        return featureCentres.get(name.toLowerCase()) ?? null;
      };
      const textColumns = columns
        .map((_, i) => i)
        .filter((i) => rows.some((row) => isNaN(Number(row[i])) && String(row[i] ?? "").trim()));
      const fromIdx = textColumns[0] ?? -1;
      const toIdx = textColumns[1] ?? -1;

      const routes = new Map<string, {
        from: string; to: string; coords: [number, number][]; value: number;
      }>();
      for (const row of rows) {
        let a: [number, number] | null = null;
        let b: [number, number] | null = null;
        let fromLabel = "";
        let toLabel = "";
        if (flowCoordColumns) {
          const fromLng = Number(row[flowCoordColumns.fromLng]);
          const fromLat = Number(row[flowCoordColumns.fromLat]);
          const toLng = Number(row[flowCoordColumns.toLng]);
          const toLat = Number(row[flowCoordColumns.toLat]);
          const sane = (lng: number, lat: number) =>
            isFinite(lng) && isFinite(lat) && Math.abs(lat) <= 90 && Math.abs(lng) <= 180;
          if (!sane(fromLng, fromLat) || !sane(toLng, toLat)) continue;
          a = [fromLng, fromLat];
          b = [toLng, toLat];
          fromLabel = fromIdx >= 0 ? String(row[fromIdx] ?? "") : `${fromLat.toFixed(2)}, ${fromLng.toFixed(2)}`;
          toLabel = toIdx >= 0 ? String(row[toIdx] ?? "") : `${toLat.toFixed(2)}, ${toLng.toFixed(2)}`;
        } else {
          if (fromIdx < 0 || toIdx < 0) continue;
          a = place(row[fromIdx]);
          b = place(row[toIdx]);
          fromLabel = joinKey(row[fromIdx]);
          toLabel = joinKey(row[toIdx]);
        }
        if (!a || !b) continue;
        // A route that starts and ends in the same place has no line to draw.
        if (a[0] === b[0] && a[1] === b[1]) continue;
        const value = Number(row[valIdx] ?? 1);
        const weight = isNaN(value) ? 1 : value;
        const key = `${fromLabel}\u0000${toLabel}`;
        const seen = routes.get(key);
        // Duplicate routes sum, for the reason duplicate graph edges do:
        // drawing one twice reads as one route and loses the count.
        if (seen) seen.value += weight;
        else routes.set(key, { from: fromLabel, to: toLabel, coords: [a, b], value: weight });
      }

      const flows = Array.from(routes.values());
      const busiest = Math.max(1, ...flows.map((f) => Math.abs(f.value)));
      return {
        ...titleOpt,
        tooltip: {
          ...tooltipStyle,
          formatter: (p: any) => {
            const route = p?.data;
            if (!route?.from) return "";
            return `<b>${route.from} → ${route.to}</b><br/>${fmtVal(Number(route.value))}`;
          },
        },
        geo: {
          map: useProjection ? GLOBE_MAP_NAME : REGION.mapName,
          projection: useProjection ? projection : null,
          aspectScale: useProjection ? 1 : 0.9,
          roam: showRoam,
          zoom,
          center: centre,
          scaleLimit: { min: 1, max: useProjection ? 8 : 12 },
          layoutCenter: fit.layoutCenter,
          layoutSize: fit.layoutSize,
          itemStyle: { areaColor: tones.noData, borderColor: tones.border, borderWidth: 0.5 },
          emphasis: { disabled: true },
        },
        series: [{
          type: "lines",
          coordinateSystem: "geo",
          data: flows.map((flow) => ({
            coords: flow.coords,
            from: flow.from,
            to: flow.to,
            value: flow.value,
            lineStyle: {
              // Bounded at both ends: unbounded, the busiest route becomes a
              // band that hides the map and the quietest becomes invisible.
              width: 1 + (Math.abs(flow.value) / busiest) * 5,
              opacity: 0.25 + (Math.abs(flow.value) / busiest) * 0.5,
            },
          })),
          // A curve separates the two directions of the same pair, which a
          // straight line would draw on top of itself.
          lineStyle: { color: colorScheme[colorScheme.length - 1], curveness: 0.3 },
          effect: { show: false },
          emphasis: { lineStyle: { width: 6, opacity: 1 } },
          z: 5,
        }],
      };
    }

    if (plot === "bubble") {
      // Points need coordinates. Explicit columns win; otherwise the centre of
      // the feature the name resolves to, which lets the choropleth's own
      // `name, value` result draw as bubbles with no extra columns.
      const points = rows
        .map((row) => {
          const value = Number(row[valIdx] ?? 0);
          if (isNaN(value)) return null;
          if (coordColumns) {
            const lng = Number(row[coordColumns.lng]);
            const lat = Number(row[coordColumns.lat]);
            if (!isFinite(lng) || !isFinite(lat)) return null;
            // Out-of-range coordinates are a column mix-up, not a place.
            if (Math.abs(lat) > 90 || Math.abs(lng) > 180) return null;
            const label = nameIdx >= 0 ? String(row[nameIdx] ?? "") : "";
            return { name: label, value: [lng, lat, value] };
          }
          const name = joinKey(row[nameIdx]);
          const centre = name ? featureCentres.get(name.toLowerCase()) : undefined;
          if (!centre) return null;
          return { name, value: [centre[0], centre[1], value] };
        })
        .filter(Boolean) as { name: string; value: number[] }[];

      const magnitudes = points.map((p) => Math.abs(p.value[2]));
      const biggest = Math.max(1, ...magnitudes);
      return {
        ...titleOpt,
        tooltip: {
          ...tooltipStyle,
          formatter: (p: any) => {
            const value = Array.isArray(p.value) ? Number(p.value[2]) : Number(p.value);
            const label = p.name || `${Number(p.value?.[1]).toFixed(3)}, ${Number(p.value?.[0]).toFixed(3)}`;
            return `<b>${label}</b><br/>${isNaN(value) ? "—" : fmtVal(value)}`;
          },
        },
        geo: {
          map: useProjection ? GLOBE_MAP_NAME : REGION.mapName,
          projection: useProjection ? projection : null,
          aspectScale: useProjection ? 1 : 0.9,
          roam: showRoam,
          zoom,
          center: centre,
          scaleLimit: { min: 1, max: useProjection ? 8 : 12 },
          layoutCenter: fit.layoutCenter,
          layoutSize: fit.layoutSize,
          // The land is a backdrop here, not an encoding: the value is in the
          // bubbles, and colouring the regions too would say the same number
          // twice.
          itemStyle: { areaColor: tones.noData, borderColor: tones.border, borderWidth: 0.5 },
          emphasis: { disabled: true },
        },
        series: [{
          type: "scatter",
          coordinateSystem: "geo",
          data: points,
          // Area carries the value. Radius would make a value ten times larger
          // a hundred times the ink.
          symbolSize: (value: number[]) =>
            6 + Math.sqrt(Math.abs(Number(value?.[2]) || 0) / biggest) * 34,
          itemStyle: {
            color: colorScheme[colorScheme.length - 1],
            opacity: 0.72,
            borderColor: "#ffffff",
            borderWidth: 1,
          },
          emphasis: { itemStyle: { opacity: 0.95, borderWidth: 2 }, scale: 1.1 },
          // Largest last, so a big bubble never hides a small one behind it.
          z: 5,
        }],
      };
    }

    return {
      ...titleOpt,
      tooltip: tooltipStyle,
      // Hidden when the tile has no room for it beside the map, rather than
      // left to sit on top of the map or run off the bottom of the tile.
      visualMap: { ...legend, show: fit.showLegend, left: MAP_PAD, top: "middle" },
      series: [{
        type: "map",
        map: useProjection ? GLOBE_MAP_NAME : REGION.mapName,
        projection: useProjection ? projection : null,
        aspectScale: useProjection ? 1 : 0.9,
        roam: showRoam,
        zoom,
        center: centre,
        scaleLimit: { min: 1, max: useProjection ? 8 : 12 },
        layoutCenter: fit.layoutCenter,
        layoutSize: fit.layoutSize,
        data,
        labelLayout: { hideOverlap: true },
        select: { itemStyle: { areaColor: "#f59e0b" } },
        // On the globe the ocean is a region of the map, so a flood-fill
        // highlight would wash the whole disc: outline the region instead.
        emphasis: {
          label: { show: true, fontSize: 11, color: "#ffffff", textBorderColor: "rgba(0,0,0,0.85)", textBorderWidth: 3, fontWeight: "bold", formatter: regionName },
          itemStyle: useProjection
            ? { areaColor: null, borderColor: tones.highlight, borderWidth: 1.6 }
            : { areaColor: "#fbbf24", borderColor: tones.border, borderWidth: 0.5 },
        },
        // No-data regions + borders (a canvas can't read CSS vars, so these are
        // resolved per theme). On the globe the sphere carries the same neutral
        // tone as unvalued land, and the borders carry the coastlines.
        itemStyle: useProjection
          ? { areaColor: tones.ocean, borderColor: tones.globeBorder, borderWidth: 0.6 }
          : { areaColor: tones.noData, borderColor: tones.border, borderWidth: 0.5 },
        label: showLabels
          ? { show: true, fontSize: 10, color: "#ffffff", textBorderColor: "rgba(0,0,0,0.8)", textBorderWidth: 2.5, formatter: regionName }
          : dataLabel,
      }],
    };
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [ready, rows, columns, advancedOptions, isGlobe, useProjection, projection, region, box, dataFit, roamView, mapIsDark, joinKey, plot, coordColumns, flowCoordColumns, featureCentres]);

  // The host box stays mounted through every state so it can be measured before
  // the chart that depends on that measurement exists. The parent
  // (.chart-builder-preview-inner) centres its children, which would otherwise
  // collapse a height:100% child to nothing.
  // ── Render telemetry ───────────────────────────────────────────────────────
  // Timed from the option being produced to ECharts reporting the paint
  // finished, which is the part a query timer cannot see. The stamp is taken
  // here rather than in an effect because a child's effects run before the
  // parent's, so an effect would start the clock after the option had already
  // been handed to the chart.
  // The 3-D globe is a separate component with its own renderer, so only the
  // 2-D map is timed here -- stamping a start that nothing can finish would
  // leave a clock running forever.
  const surface = `map:${region}`;
  const stampedOption = React.useRef<unknown>(null);
  if (!isGlobe && option && stampedOption.current !== option) {
    stampedOption.current = option;
    startRender(surface);
  }

  const host = (child: React.ReactNode) => (
    <div
      ref={hostRef}
      style={{ position: "relative", display: "flex", width: "100%", height: "100%", flex: 1, alignSelf: "stretch", minHeight: 160 }}
    >
      {child}
    </div>
  );
  const notice = (text: string, color: string) => (
    <div style={{ display: "flex", alignItems: "center", justifyContent: "center", width: "100%", height: "100%", color, fontSize: 13 }}>{text}</div>
  );

  if (error) return host(
    <div style={{ display: "flex", flexDirection: "column", alignItems: "center", justifyContent: "center", gap: 8, width: "100%", height: "100%", color: "#ef4444", fontSize: 13 }}>
      <span>{error}</span>
      <button type="button" onClick={() => setLoadAttempt((n) => n + 1)} style={{ border: "1px solid currentColor", borderRadius: 6, padding: "4px 10px", background: "transparent", color: "inherit", cursor: "pointer", fontSize: 12 }}>Retry</button>
    </div>,
  );
  // The globe's map has to be registered before an option can name it — hold the
  // chart for that frame rather than flashing the flat map first.
  if (!ready || (mode === "globe" && canProject && !projection)) return host(notice("Loading map…", chartTone.muted));

  if (geoDiagnosis && geoDiagnosis.kind !== "ok") {
    // Each of these is a different thing to do next, so each says a different
    // thing. The previous single message sent someone to look at their data
    // when the fix was often the column picker or the map region.
    const message =
      geoDiagnosis.kind === "no-geographic-column"
        ? "No column in this result looks geographic. A map needs a column of place names or codes — pick one, or choose a different chart type."
        : geoDiagnosis.kind === "all-null"
          ? `Every geography value in this result is empty (${geoDiagnosis.unmatched} row${geoDiagnosis.unmatched === 1 ? "" : "s"}). Check the query's grouping or filters.`
          : `No geography in this result matches the ${region} map${
              geoDiagnosis.sample.length
                ? ` — for example ${geoDiagnosis.sample.map((s) => `"${s}"`).join(", ")}`
                : ""
            }. Try a different map region, or check the names against the map's own spelling.`;
    return host(notice(message, chartTone.muted));
  }

  // Author-selected 3-D globe: delegate to the chunk that statically imports echarts-gl.
  if (isGlobe) {
    return host(
      <WorldMapGlobe
        rows={rows}
        columns={columns}
        geoJson={geoCache["world"]}
        advancedOptions={advancedOptions}
      />
    );
  }

  if (!option) return host(null);

  const unmatched = geoDiagnosis?.kind === "ok" ? geoDiagnosis.unmatched : 0;
  // Two different ways a map can be showing less than the question asked for,
  // in one place: rows the server did not send, and rows it sent that no
  // feature on this map answers to. Both look like a complete map otherwise.
  const shortfall: string[] = [];
  if (truncated) shortfall.push(`largest ${rows.length.toLocaleString()} shown`);
  if (unmatched > 0) shortfall.push(`${unmatched.toLocaleString()} unmapped`);

  return host(
    <>
    {shortfall.length > 0 && (
      <div
        title={[
          truncated
            ? `The result was capped, so this map shows the largest ${rows.length.toLocaleString()} regions by value.`
            : "",
          unmatched > 0 && geoDiagnosis?.sample.length
            ? `Not on the ${region} map: ${geoDiagnosis.sample.join(", ")}${
                unmatched > geoDiagnosis.sample.length ? ", …" : ""
              }`
            : unmatched > 0
              ? `${unmatched.toLocaleString()} value(s) match no feature on the ${region} map.`
              : "",
        ].filter(Boolean).join(" ") || undefined}
        style={{
          position: "absolute", top: 6, right: 8, zIndex: 5,
          display: "flex", alignItems: "center", gap: 5,
          padding: "2px 7px", borderRadius: 6,
          background: "rgba(245,158,11,0.12)", border: "1px solid rgba(245,158,11,0.45)",
          color: "#b45309", fontSize: 10.5, fontWeight: 600,
          cursor: "help",
          pointerEvents: "auto",
        }}
      >
        <i className="fas fa-triangle-exclamation" style={{ fontSize: 9 }} />
        <span>{shortfall.join(" · ")}</span>
      </div>
    )}
    <ReactECharts
      option={option}
      style={{ width: "100%", height: "100%", cursor: onCrossFilter ? "pointer" : undefined }}
      onChartReady={(instance: any) => { eRef.current = instance; }}
      onEvents={{
        // `endRender` ignores a finish with no matching start, so a pan or a
        // resize does not get recorded as a data render.
        finished: () => {
          endRender(surface, {
            rows: rows.length,
            drawn: geoDiagnosis?.kind === "ok" ? geoDiagnosis.matched : 0,
          });
        },
        ...(onCrossFilter ? {
          click: (params: any) => {
            if (params?.name === GLOBE_SPHERE_REGION) return;   // the ocean is not a place
            const val = params?.name || (Array.isArray(params?.value) ? String(params.value[0]) : "");
            if (val) onCrossFilter(String(val));
          },
        } : {}),
        // Auto-reveal more labels as the user zooms in (debounced).
        georoam: () => {
          const inst = eRef.current;
          if (!inst) return;
          clearTimeout(roamTimer.current);
          roamTimer.current = setTimeout(() => {
            const s = inst.getOption()?.series?.[0];
            const z = Number(s?.zoom) || 1;
            // Preserve the viewer's manual pan/zoom for the session — don't
            // fight it on the label-density re-render. The data fit still
            // reapplies when the underlying data changes.
            setRoamView((prev) => {
              const next = Array.isArray(s?.center) ? [Number(s.center[0]), Number(s.center[1])] : prev?.center ?? null;
              if (prev && Math.abs(prev.zoom - z) < 0.05
                && prev.center?.[0] === next?.[0] && prev.center?.[1] === next?.[1]) return prev;
              return { zoom: z, center: next };
            });
          }, 160);
        },
      }}
    />
    </>
  );
};

interface ChartPreviewProps {
  /** Called when user clicks a data point in dashboard view — enables cross-filtering */
  onCrossFilter?: (value: string) => void;
  /** Called after downloadPng/downloadCsv are defined, so parent can invoke them */
  onRegisterExports?: (exports: { downloadPng: () => void; downloadCsv: () => void }) => void;
}

const ChartPreview: React.FC<ChartPreviewProps> = ({ onCrossFilter, onRegisterExports }) => {
  const { chartId, selectedTemplate, selectedDatasetId, previewOptions, sqlPreview, description, chartType, advancedOptions, cancelRunningQuery, runContext, runPreviewQuery, registerThumbnailCapture, readOnly } = useChartBuilder();
  const { theme: appTheme } = useTheme();
  const isDark = appTheme === "dark";
  const echartsInstanceRef = useRef<any>(null);
  const previewCardRef = useRef<HTMLDivElement>(null);
  const previewInnerRef = useRef<HTMLDivElement>(null);

  // ── Download helpers ─────────────────────────────────────────────────────────
  const downloadPng = useCallback(() => {
    if (!echartsInstanceRef.current) return;
    const url = echartsInstanceRef.current.getDataURL({ type: 'png', pixelRatio: 2, backgroundColor: '#fff' });
    const a = document.createElement('a');
    a.href = url;
    a.download = 'chart.png';
    a.click();
  }, []);

  const downloadCsv = useCallback(() => {
    const cols = sqlPreview.dataColumns;
    const rows = sqlPreview.dataRows;
    if (!cols?.length || !rows?.length) return;
    const escape = (v: any) => {
      const s = v === null || v === undefined ? '' : String(v);
      return s.includes(',') || s.includes('"') || s.includes('\n') ? `"${s.replace(/"/g, '""')}"` : s;
    };
    const csv = [cols.map(escape).join(','), ...rows.map(r => r.map(escape).join(','))].join('\n');
    const blob = new Blob([csv], { type: 'text/csv' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = 'chart.csv';
    a.click();
    URL.revokeObjectURL(url);
  }, [sqlPreview.dataColumns, sqlPreview.dataRows]);

  useEffect(() => {
    onRegisterExports?.({ downloadPng, downloadCsv });
  }, [onRegisterExports, downloadPng, downloadCsv]);

  // Snapshot the rendered chart as a Library preview. ECharts snapshots itself
  // (fast, crisp); other renderers (table, big-number, map) fall back to
  // html-to-image of the chart body so EVERY chart type gets a real preview.
  // Both sources then go through encodeThumbnail, which fixes the geometry,
  // format and size budget in one place — see utils/thumbnail.ts. The ground is
  // read off the rendered node, so the stored preview carries the surface the
  // chart was actually authored against in either theme.
  const captureThumbnail = useCallback(async (): Promise<string | null> => {
    const background = surfaceColor(previewInnerRef.current ?? previewCardRef.current);
    try {
      const inst = echartsInstanceRef.current;
      if (inst && typeof inst.getDataURL === "function") {
        // PNG here, not JPEG: getDataURL takes no quality argument, so a JPEG
        // from it would be re-encoded from an already-lossy source.
        const snapshot = inst.getDataURL({ type: "png", pixelRatio: 1, backgroundColor: background });
        const encoded = await encodeThumbnail(snapshot, background);
        if (encoded) return encoded;
      }
      const node = previewInnerRef.current ?? previewCardRef.current;
      if (!node) return null;
      const { toPng } = await import("html-to-image");
      const raster = await toPng(node, { pixelRatio: 1, backgroundColor: background, cacheBust: true, skipFonts: true });
      return await encodeThumbnail(raster, background);
    } catch {
      return null;
    }
  }, []);

  // The chart builder persists it on save.
  useEffect(() => {
    registerThumbnailCapture?.(captureThumbnail);
    return () => registerThumbnailCapture?.(null);
  }, [registerThumbnailCapture, captureThumbnail]);

  // Preview backfill. A chart's preview is captured when the chart is saved, so
  // charts that predate previews carry none and would sit on the placeholder
  // until someone happened to re-save each one. Settings → Maintenance opens
  // each chart here with ?capture=1; this stores the preview once the chart has
  // actually rendered, then reports back so the job can advance. Without the
  // flag nothing below runs, so a normal edit session is untouched.
  //
  // The path is checked as well as the flag. A dashboard is captured at
  // /dashboards/{id}/view?capture=1, and every chart it contains renders under
  // that same URL — so a flag-only test had the dashboard pass quietly rewrite
  // the preview of each chart on the dashboard from a dashboard-sized tile,
  // which is neither the capture the chart pass makes nor work that pass
  // accounted for.
  const backfilledRef = useRef(false);
  useEffect(() => {
    if (backfilledRef.current || !chartId) return;
    if (!previewOptions || sqlPreview.isRunning || !sqlPreview.dataRows?.length) return;
    if (new URLSearchParams(window.location.search).get("capture") !== "1") return;
    if (window.location.pathname !== `/charts/${chartId}`) return;
    backfilledRef.current = true;

    // `ok` says whether a preview was actually stored. Without it the pass
    // counts a refused capture as a capture, reports the run as complete and
    // leaves the operator with a Library that is still missing previews and a
    // Maintenance page insisting everything is current.
    const report = (stored: boolean) => {
      try {
        if (window.parent && window.parent !== window) {
          window.parent.postMessage(
            { type: "kaveon-chart-thumb-done", id: String(chartId), ok: stored },
            window.location.origin,
          );
        }
      } catch { /* the job falls back to its own timeout */ }
    };

    // Storing a preview is `PATCH /charts/{id}`, which `can_write` governs, so
    // a read-only caller's capture would be refused. The pass is told that now
    // rather than after a round trip whose answer the builder already knows.
    if (readOnly) {
      report(false);
      return;
    }

    // Let the render settle (ECharts animates in) before snapshotting.
    const timer = window.setTimeout(() => {
      void (async () => {
        let stored = false;
        try {
          const thumb = await captureThumbnail();
          if (thumb) {
            const response = await msalFetch(`${API_BASE}/api/v1/charts/${chartId}`, {
              method: "PATCH",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({ thumbnail: thumb }),
            });
            stored = response.ok;
          }
        } catch { /* a preview is never worth failing on */ }
        report(stored);
      })();
    }, 900);
    return () => clearTimeout(timer);
  }, [chartId, readOnly, previewOptions, sqlPreview.isRunning, sqlPreview.dataRows, captureThumbnail]);

  const hasOption = Boolean(previewOptions);

  const subtitle = (() => {
    if (!selectedDatasetId) return "Choose a dataset";
    return "";
  })();

  const runtimeLabel = (() => {
    if (!hasOption || sqlPreview.durationMs == null || sqlPreview.durationMs <= 0) return "";
    return formatDuration(sqlPreview.durationMs);
  })();

  // Map legend position values to ECharts positions
  const legendPosMap: Record<string, { left: string; top?: string }> = {
    top: { left: "center", top: "top" },
    topCenter: { left: "center", top: "top" },
    bottom: { left: "center", top: "bottom" },
    bottomCenter: { left: "center", top: "bottom" },
    left: { left: "left", top: "middle" },
    right: { left: "right", top: "middle" },
  };

  let chartOptions = previewOptions || {};
  // Always ensure chartOptions.title is an object with a text property
  let titleText = "";
  if (typeof chartOptions.title === "object" && chartOptions.title !== null && "text" in chartOptions.title) {
    titleText = chartOptions.title.text;
  } else if (typeof chartOptions.title === "string") {
    titleText = chartOptions.title;
  }
  chartOptions = {
    ...chartOptions,
    title: {
      text: titleText,
      left: "center",
      top: 5,
      textStyle: {
        fontSize: Number(chartOptions.titleSize) || 20,
        fontWeight: "bold",
        fontFamily: chartOptions.titleFont || "sans-serif",
      },
    },
  };
  // Set legend position and clean up non-standard properties
  if (chartOptions.legend) {
    const { order, ...legendProps } = chartOptions.legend;
    const pos = legendProps.left ? (legendPosMap[legendProps.left] || { left: "center", top: "top" }) : { left: "center", top: "top" };
    chartOptions = {
      ...chartOptions,
      legend: {
        ...legendProps,
        left: pos.left,
        top: pos.top,
        data: order && Array.isArray(order) && order.length > 0 ? order : legendProps.data,
        textStyle: {
          fontSize: 12,
          color: "#475569",
          fontFamily: 'Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif',
          ...(legendProps.textStyle || {}),
        },
        itemGap: 16,
        itemWidth: 12,
        itemHeight: 12,
        icon: legendProps.icon || "roundRect",
      },
    };
  }

  // Prevent label overlapping - handle both single and array xAxis/yAxis
  if (chartOptions.xAxis) {
    if (Array.isArray(chartOptions.xAxis)) {
      chartOptions = {
        ...chartOptions,
        xAxis: chartOptions.xAxis.map((axis: any) => ({
          ...axis,
          axisLabel: {
            ...(axis.axisLabel || {}),
            hideOverlap: true,
            overflow: 'truncate',
            rotate: 0,
            margin: 12,
          },
        })),
      };
    } else {
      chartOptions = {
        ...chartOptions,
        xAxis: {
          ...chartOptions.xAxis,
          axisLabel: {
            ...(chartOptions.xAxis.axisLabel || {}),
            hideOverlap: true,
            overflow: 'truncate',
            rotate: 0,
            margin: 12,
          },
        },
      };
    }
  }

  if (chartOptions.yAxis) {
    if (Array.isArray(chartOptions.yAxis)) {
      chartOptions = {
        ...chartOptions,
        yAxis: chartOptions.yAxis.map((axis: any) => ({
          ...axis,
          axisLabel: {
            ...(axis.axisLabel || {}),
            hideOverlap: true,
            overflow: 'truncate',
            margin: 10,
          },
        })),
      };
    } else {
      chartOptions = {
        ...chartOptions,
        yAxis: {
          ...chartOptions.yAxis,
          axisLabel: {
            ...(chartOptions.yAxis.axisLabel || {}),
            hideOverlap: true,
            overflow: 'truncate',
            margin: 10,
          },
        },
      };
    }
  }

  // ── Global aesthetics ────────────────────────────────────────────────────────
  // Tooltip — polished card style applied to every chart type
  if (chartOptions.tooltip) {
    const tooltipBase = {
      appendToBody: true,
      confine: true,
      backgroundColor: "rgba(255, 255, 255, 0.97)",
      borderColor: "#e2e8f0",
      borderWidth: 1,
      padding: [10, 14],
      textStyle: {
        color: "#1e293b",
        fontSize: 12,
        lineHeight: 20,
        fontFamily: 'Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif',
      },
      extraCssText:
        "box-shadow: 0 8px 24px rgba(0,0,0,0.12); border-radius: 8px; pointer-events: none; z-index: 99999;",
    };
    if (Array.isArray(chartOptions.tooltip)) {
      chartOptions = {
        ...chartOptions,
        tooltip: chartOptions.tooltip.map((t: any) => ({ ...tooltipBase, ...t })),
      };
    } else {
      chartOptions = {
        ...chartOptions,
        tooltip: { ...tooltipBase, ...chartOptions.tooltip },
      };
    }
  }

  // Data labels — professional typography with position-aware contrast
  const labelStep: number = (advancedOptions as any)?.chartTypeOptions?.labelStep ?? 1;
  const labelNumFmt: string = (advancedOptions as any)?.chartTypeOptions?.labelNumberFormat || "none";
  const isShareChart = chartType?.endsWith("_share") || false;
  const fmtLabelNum = (v: number): string => {
    if (isShareChart) return `${v.toFixed(1)}%`;
    if (labelNumFmt === "k") return `${(v / 1e3).toFixed(1)}K`;
    if (labelNumFmt === "m") return `${(v / 1e6).toFixed(1)}M`;
    if (labelNumFmt === "b") return `${(v / 1e9).toFixed(1)}B`;
    if (labelNumFmt === "t") return `${(v / 1e12).toFixed(1)}T`;
    return v.toLocaleString();
  };

  // chartTypeOptions flags are the authoritative source for line chart labels/markers.
  // These are always correctly set via the checkbox handlers regardless of what
  // happens to previewOptions.series during state updates.
  const ctOpts = (advancedOptions as any)?.chartTypeOptions || {};
  const ctShowDataLabels: boolean | undefined = ctOpts.showDataLabels;
  const ctShowMarkers: boolean | undefined = ctOpts.showMarkers;

  if (chartOptions.series && Array.isArray(chartOptions.series)) {
    chartOptions = {
      ...chartOptions,
      series: chartOptions.series.map((series: any) => {
        const isLineSeries = series.type === 'line';

        // For line series, chartTypeOptions.showDataLabels is authoritative.
        // For other series, fall back to series.label?.show.
        const labelShouldShow = isLineSeries && ctShowDataLabels !== undefined
          ? ctShowDataLabels === true
          : Boolean(series.label?.show);

        if (!labelShouldShow) {
          return {
            ...series,
            label: { ...(series.label || {}), show: false },
          };
        }

        const pos = (series.label?.position) || "top";
        const isInside =
          pos === "inside" || pos === "insideTop" || pos === "insideBottom" ||
          pos === "insideLeft" || pos === "insideRight" || pos === "insideTopLeft" ||
          pos === "insideTopRight" || pos === "insideBottomLeft" || pos === "insideBottomRight";

        const font = 'Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif';
        const existingFormatter = series.label?.formatter;

        // Shared label style. Light mode: a white pill (reads on busy charts).
        // Dark mode: NO box — a faint dark pill just blended into the canvas and
        // looked unreadable; bright text + a dark shadow is far clearer.
        const pillStyle = isDark
          ? {
              backgroundColor: "transparent",
              borderWidth: 0,
              padding: [2, 4] as [number, number],
              color: "#ffffff",
              fontSize: 11,
              fontWeight: "700",
              fontFamily: font,
            }
          : {
              backgroundColor: "rgba(255,255,255,0.92)",
              borderRadius: 4,
              padding: [3, 6] as [number, number],
              borderColor: "#e2e8f0",
              borderWidth: 1,
              color: "#334155",
              fontSize: 11,
              fontWeight: "600",
              fontFamily: font,
            };

        const styledLabel: any = {
          ...(series.label || {}),
          show: true,  // always true — we only reach here when label should show
          position: pos,
          fontSize: 11,
          fontWeight: isInside ? "700" : "600",
          fontFamily: font,
          // Inside labels sit on coloured fills (white + shadow reads on both
          // themes). Outside labels sit in the pill, so always use the pill's
          // theme-aware text colour — don't inherit a hardcoded slate that would
          // be dark-on-dark.
          color: isInside ? "#ffffff" : pillStyle.color,
          textShadowColor: isInside ? "rgba(0,0,0,0.45)" : (isDark ? "rgba(0,0,0,0.6)" : "rgba(255,255,255,0.9)"),
          textShadowBlur: isInside ? 4 : 3,
          ...(!isInside && { ...pillStyle }),
        };

        // For line series, always set a clean formatter driven by labelStep.
        // The original series formatter is marker-position-based (returns "" at most points)
        // and must not leak through — we fully own the formatting here.
        if (isLineSeries) {
          if (labelStep > 1 && !isInside) {
            delete styledLabel.backgroundColor;
            delete styledLabel.borderRadius;
            delete styledLabel.padding;
            delete styledLabel.borderColor;
            delete styledLabel.borderWidth;
            styledLabel.rich = { pill: { ...pillStyle, padding: [3, 6] } };
            styledLabel.formatter = (params: any) => {
              if (params.dataIndex % labelStep !== 0) return "";
              return `{pill|${fmtLabelNum(Number(params.value ?? 0))}}`;
            };
          } else if (labelStep > 1) {
            styledLabel.formatter = (params: any) => {
              if (params.dataIndex % labelStep !== 0) return "";
              return fmtLabelNum(Number(params.value ?? 0));
            };
          } else {
            styledLabel.formatter = (params: any) => fmtLabelNum(Number(params.value ?? 0));
          }
        } else if (labelStep > 1 && !isInside && typeof existingFormatter !== "string") {
          // Non-line density + outside pill
          delete styledLabel.backgroundColor;
          delete styledLabel.borderRadius;
          delete styledLabel.padding;
          delete styledLabel.borderColor;
          delete styledLabel.borderWidth;
          styledLabel.rich = { pill: { ...pillStyle, padding: [3, 6] } };
          styledLabel.formatter = (params: any) => {
            if (params.dataIndex % labelStep !== 0) return "";
            const val = typeof existingFormatter === "function"
              ? String(existingFormatter(params))
              : fmtLabelNum(Number(params.value ?? 0));
            return `{pill|${val}}`;
          };
        } else if (labelStep > 1) {
          styledLabel.formatter = (params: any) => {
            if (params.dataIndex % labelStep !== 0) return "";
            if (typeof existingFormatter === "function") return existingFormatter(params);
            if (typeof existingFormatter === "string") return existingFormatter;
            return fmtLabelNum(Number(params.value ?? 0));
          };
        } else if (!styledLabel.formatter) {
          styledLabel.formatter = (params: any) => fmtLabelNum(Number(params.value ?? 0));
        }

        // For line series, ctShowMarkers is authoritative when set.
        // For other series, read from showSymbol state.
        const markersEnabled = isLineSeries && ctShowMarkers !== undefined
          ? ctShowMarkers === true
          : (series.showSymbol !== false && series.showSymbol !== undefined);

        // Sync marker dots to exactly the same positions as visible labels
        // (labelStep=1 → every point, labelStep=N → every Nth point).
        const showSymbolFinal = markersEnabled
          ? (dataIndex: number) => dataIndex % labelStep === 0
          : false;

        // ECharts cannot anchor labels when symbol is 'none' — use a hidden circle.
        const symbolForRender = series.symbol === 'none' ? 'circle' : series.symbol;

        return {
          ...series,
          symbol: symbolForRender,
          showSymbol: showSymbolFinal,
          labelLayout: { hideOverlap: true },
          label: styledLabel,
          emphasis: {
            ...(series.emphasis || {}),
            label: { show: false },
          },
        };
      }),
    };
  }

  // ── Reference lines (markLine) ───────────────────────────────────────────────
  const referenceLines: any[] = (advancedOptions as any)?.chartTypeOptions?.referenceLines || (advancedOptions as any)?.referenceLines || [];
  if (referenceLines.length > 0 && Array.isArray(chartOptions.series) && chartOptions.series.length > 0) {
    const markLineData = referenceLines
      .filter((rl: any) => rl.value !== '' && rl.value !== null && rl.value !== undefined)
      .map((rl: any) => ({
        name: rl.label || '',
        yAxis: Number(rl.value),
        lineStyle: {
          color: rl.color || '#ef4444',
          type: rl.style || 'dashed',
          width: 2,
        },
        label: {
          show: Boolean(rl.label),
          formatter: rl.label || '',
          position: 'end',
          color: rl.color || '#ef4444',
          fontSize: 11,
          fontWeight: 600,
        },
      }));

    if (markLineData.length > 0) {
      chartOptions = {
        ...chartOptions,
        series: chartOptions.series.map((s: any, i: number) => {
          if (i !== 0) return s; // Only attach to first series to avoid duplicate lines
          return {
            ...s,
            markLine: {
              silent: true,
              animation: false,
              symbol: ['none', 'none'],
              data: markLineData,
            },
          };
        }),
      };
    }
  }

  // Configure grid spacing to reduce top space and add bottom space
  if (!chartOptions.grid) {
    chartOptions = {
      ...chartOptions,
      grid: {
        left: '10%',
        right: '10%',
        top: titleText ? '12%' : '8%',
        bottom: '12%',
        containLabel: true,
      },
    };
  } else {
    chartOptions = {
      ...chartOptions,
      grid: {
        ...chartOptions.grid,
        top: chartOptions.grid.top || (titleText ? '12%' : '8%'),
        bottom: chartOptions.grid.bottom || '12%',
        containLabel: true,
      },
    };
  }

  const hasData = hasOption && !sqlPreview.isRunning && !!sqlPreview.dataRows?.length;

  return (
    <div
      ref={previewCardRef}
      className="chart-builder-preview-card"
    >
      <div className="chart-builder-preview-header">
        <div className="chart-builder-preview-meta">
          {subtitle && <div>{subtitle}</div>}
          {sqlPreview.approx && (
            <span
              className="chart-estimated"
              title={"Distinct counts here are estimated from a sketch rather than counted row by row, "
                + "which is what lets this answer immediately instead of reading the whole table. "
                + "Values are within a few per cent, and groups that sit close together can swap order."}
            >
              Estimated
            </span>
          )}
        </div>
        <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
          {/* In a dashboard tile the tile title already shows an info icon next to
              the name — don't render a second one here. */}
          {description && description.trim() && !(runContext || '').startsWith('dashboard') && (
            <div className="chart-info-icon-container">
              <i
                className="fas fa-info-circle chart-info-icon"
                title={description}
              />
              <div className="chart-info-tooltip">
                {description}
              </div>
            </div>
          )}
        </div>
      </div>
      <div
        ref={previewInnerRef}
        className={
          hasOption && !sqlPreview.isRunning
            ? "chart-builder-preview-inner"
            : "chart-builder-preview-inner chart-builder-preview-inner-empty"
        }
      >
        {hasOption && !sqlPreview.isRunning && (chartType === "table" || chartType === "pivot_table") ? (
          <TableRenderer
            rows={(previewOptions as any)?._rows ?? sqlPreview.dataRows}
            columns={(previewOptions as any)?._columns ?? sqlPreview.dataColumns}
            isPivot={chartType === "pivot_table"}
            advancedOptions={advancedOptions}
          />
        ) : hasOption && !sqlPreview.isRunning && (chartType === "big_number" || chartType === "big_number_trend") ? (
          <BigNumberKpiCard options={chartOptions} rows={sqlPreview.dataRows} columns={sqlPreview.dataColumns} chartType={chartType} />
        ) : hasOption && !sqlPreview.isRunning && (chartType === "world_map" || chartType === "bubble_map" || chartType === "flow_map") ? (
          <WorldMapRenderer
            rows={(previewOptions as any)?._rows ?? sqlPreview.dataRows}
            columns={(previewOptions as any)?._columns ?? sqlPreview.dataColumns}
            advancedOptions={advancedOptions}
            onCrossFilter={onCrossFilter}
            truncated={sqlPreview.resultTruncated === true}
            plot={chartType === "bubble_map" ? "bubble" : chartType === "flow_map" ? "flow" : "choropleth"}
          />
        ) : hasOption && !sqlPreview.isRunning && chartType && getPlugin(chartType)?.Renderer ? (
          (() => {
            const PluginRenderer = getPlugin(chartType)!.Renderer!;
            return <PluginRenderer options={chartOptions} rows={sqlPreview.dataRows} columns={sqlPreview.dataColumns} />;
          })()
        ) : hasOption && !sqlPreview.isRunning ? (
          <ReactECharts
            option={applyChartTheme(chartOptions, isDark)}
            style={{ width: "100%", height: "100%", cursor: onCrossFilter ? 'pointer' : undefined }}
            key={
              // Force re-render when xAxis date format changes
              (chartOptions.xAxis && chartOptions.xAxis.axisLabel && chartOptions.xAxis.axisLabel.formatter ? chartOptions.xAxisDateFormat || chartOptions.xAxis.axisLabel.formatter.toString() : 'default')
            }
            onChartReady={(instance: any) => { echartsInstanceRef.current = instance; }}
            onEvents={onCrossFilter ? {
              click: (params: any) => {
                const val = params.name || (Array.isArray(params.value) ? String(params.value[0]) : String(params.value ?? ''));
                if (val) onCrossFilter(val);
              },
            } : undefined}
          />
        ) : sqlPreview.isRunning ? (
          <div className="chart-preview-loading-state">
            <div className="chart-loading-animation">
              <div className="chart-loading-bars">
                <div className="chart-loading-bar" style={{ animationDelay: '0s' }}></div>
                <div className="chart-loading-bar" style={{ animationDelay: '0.1s' }}></div>
                <div className="chart-loading-bar" style={{ animationDelay: '0.2s' }}></div>
                <div className="chart-loading-bar" style={{ animationDelay: '0.3s' }}></div>
                <div className="chart-loading-bar" style={{ animationDelay: '0.4s' }}></div>
              </div>
              <div className="chart-loading-spinner"></div>
            </div>
            <div className="chart-loading-text">
              {(runContext || '').startsWith('dashboard') ? 'Querying…' : 'Rendering your chart...'}
            </div>
            {(runContext || '').startsWith('dashboard') && (
              <button
                onClick={cancelRunningQuery}
                style={{
                  marginTop: 10,
                  padding: '5px 14px',
                  background: 'transparent',
                  border: '1px solid var(--border)',
                  borderRadius: 6,
                  cursor: 'pointer',
                  fontSize: 12,
                  color: 'var(--text-secondary)',
                }}
              >
                Cancel
              </button>
            )}
          </div>
        ) : sqlPreview.error ? (
          <div className="chart-preview-empty-state" style={{ padding: 16, textAlign: 'center' }}>
            <i className="fas fa-triangle-exclamation" style={{ fontSize: 30, color: 'var(--warning)', marginBottom: 10 }} />
            <div className="chart-preview-empty-title" style={{ color: 'var(--text-primary)' }}>Couldn&apos;t load this chart</div>
            <div style={{ fontSize: 12, color: 'var(--text-secondary)', marginTop: 6, maxWidth: 360, wordBreak: 'break-word', lineHeight: 1.4 }}>
              {String(sqlPreview.error).includes("DISTRIBUTED_EXECUTION_ERROR")
                ? "The Engine could not finish the query. Retry or open SQL for details."
                : String(sqlPreview.error).slice(0, 160)}
            </div>
            <button
              onClick={() => { void runPreviewQuery(true); }}
              style={{
                marginTop: 12, padding: '5px 14px', background: 'transparent',
                border: '1px solid var(--border)', borderRadius: 6, cursor: 'pointer',
                fontSize: 12, color: 'var(--text-secondary)',
              }}
            >
              Retry
            </button>
          </div>
        ) : (
          <div className="chart-preview-empty-state">
            <svg className="chart-preview-placeholder-icon" width="120" height="120" viewBox="0 0 120 120" fill="none" xmlns="http://www.w3.org/2000/svg">
              <rect x="10" y="70" width="15" height="40" rx="2" fill="#cbd5e1" opacity="0.6">
                <animate attributeName="height" values="40;60;40" dur="1.5s" repeatCount="indefinite" />
                <animate attributeName="y" values="70;50;70" dur="1.5s" repeatCount="indefinite" />
              </rect>
              <rect x="35" y="50" width="15" height="60" rx="2" fill="#cbd5e1" opacity="0.7">
                <animate attributeName="height" values="60;80;60" dur="1.5s" begin="0.2s" repeatCount="indefinite" />
                <animate attributeName="y" values="50;30;50" dur="1.5s" begin="0.2s" repeatCount="indefinite" />
              </rect>
              <rect x="60" y="40" width="15" height="70" rx="2" fill="#94a3b8" opacity="0.8">
                <animate attributeName="height" values="70;90;70" dur="1.5s" begin="0.4s" repeatCount="indefinite" />
                <animate attributeName="y" values="40;20;40" dur="1.5s" begin="0.4s" repeatCount="indefinite" />
              </rect>
              <rect x="85" y="55" width="15" height="55" rx="2" fill="#cbd5e1" opacity="0.7">
                <animate attributeName="height" values="55;75;55" dur="1.5s" begin="0.6s" repeatCount="indefinite" />
                <animate attributeName="y" values="55;35;55" dur="1.5s" begin="0.6s" repeatCount="indefinite" />
              </rect>
            </svg>
            <div className="chart-preview-empty-title">Configure your chart to see preview</div>
          </div>
        )}
      </div>
    </div>
  );
};

export default ChartPreview;
