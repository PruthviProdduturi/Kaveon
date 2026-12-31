"use client";

import React, { useEffect, useMemo, useRef, useState } from "react";
import Link from "next/link";
import { usePathname } from "next/navigation";
import { DOCS_ITEMS, DOCS_NAV, docsMeta, type DocsItem } from "./manifest";
import { unknownText } from "../Reading";

type Section = { title: string; page: string; href: string; text: string };
/** The index and how much of it is actually there: a page that would not load is counted, never silently dropped. */
type Index = { sections: Section[]; unread: number; total: number };
const slugify = (s: string) => s.toLowerCase().trim().replace(/[^a-z0-9\s-]/g, "").replace(/\s+/g, "-");

async function buildIndex(signal: AbortSignal): Promise<Index> {
  let unread = 0;
  const pages = await Promise.all(DOCS_ITEMS.map(async (item) => {
    try {
      const response = await fetch(item.href, { signal });
      if (!response.ok) { unread += 1; return []; }
      const documentNode = new DOMParser().parseFromString(await response.text(), "text/html");
      const root = documentNode.querySelector(".docs-prose");
      if (!root) { unread += 1; return []; }
      return Array.from(root.querySelectorAll<HTMLElement>("h1, h2, h3")).map((heading) => {
        const parts = [heading.textContent ?? ""];
        let node = heading.nextElementSibling;
        while (node && !/^H[1-3]$/.test(node.tagName)) { parts.push(node.textContent ?? ""); node = node.nextElementSibling; }
        const id = heading.id || slugify(heading.textContent ?? "");
        return { title: heading.textContent ?? item.title, page: item.title, href: `${item.href}${id ? `#${id}` : ""}`, text: parts.join(" ") };
      });
    } catch (error) {
      // One unreachable page must not take the whole index down with it; it is
      // counted and the reader is told the index is partial.
      if (error instanceof DOMException && error.name === "AbortError") throw error;
      unread += 1;
      return [];
    }
  }));
  return { sections: pages.flat(), unread, total: DOCS_ITEMS.length };
}

/* Inline rather than in docs.css: tokens only, so it reads correctly in both themes. */
const retryStyle: React.CSSProperties = {
  padding: 0, border: 0, background: "none", color: "var(--accent)",
  font: "inherit", textDecoration: "underline", cursor: "pointer",
};

function excerpt(text: string, query: string) {
  const clean = text.replace(/\s+/g, " ").trim();
  const match = clean.toLowerCase().indexOf(query.toLowerCase());
  const start = Math.max(0, match < 0 ? 0 : match - 65);
  const end = Math.min(clean.length, start + 180);
  return `${start ? "…" : ""}${clean.slice(start, end)}${end < clean.length ? "…" : ""}`;
}

export function DocsShell({ children }: { children: React.ReactNode }) {
  const pathname = usePathname();
  const previousPathname = useRef(pathname);
  const contentRef = useRef<HTMLDivElement>(null);
  const indexRef = useRef<Section[]>([]);
  const [toc, setToc] = useState<{ id: string; text: string; level: number }[]>([]);
  const [activeId, setActiveId] = useState("");
  const [query, setQuery] = useState("");
  const [indexState, setIndexState] = useState<"idle" | "loading" | "ready" | "error">("idle");
  const [unread, setUnread] = useState({ unread: 0, total: 0 });
  const [mobileOpen, setMobileOpen] = useState(false);
  const [navOverrides, setNavOverrides] = useState<Record<string, boolean>>({});
  const meta = docsMeta(pathname);

  useEffect(() => {
    const root = contentRef.current;
    if (!root) return;
    const headings = Array.from(root.querySelectorAll<HTMLHeadingElement>(".docs-prose h2, .docs-prose h3"));
    const anchors: HTMLAnchorElement[] = [];
    const items = headings.map((heading) => {
      if (!heading.id) heading.id = slugify(heading.textContent || "");
      const anchor = document.createElement("a");
      anchor.className = "docs-heading-anchor"; anchor.href = `#${heading.id}`; anchor.textContent = "#";
      anchor.setAttribute("aria-label", `Link to ${heading.textContent}`); heading.append(anchor); anchors.push(anchor);
      return { id: heading.id, text: heading.childNodes[0]?.textContent || "", level: heading.tagName === "H3" ? 3 : 2 };
    });
    setToc(items); setActiveId(items[0]?.id ?? "");
    const observer = new IntersectionObserver((entries) => {
      const visible = entries.filter((entry) => entry.isIntersecting).sort((a, b) => a.boundingClientRect.top - b.boundingClientRect.top);
      if (visible[0]) setActiveId((visible[0].target as HTMLElement).id);
    }, { rootMargin: "0px 0px -70% 0px" });
    headings.forEach((heading) => observer.observe(heading));
    return () => { observer.disconnect(); anchors.forEach((anchor) => anchor.remove()); };
  }, [pathname]);

  useEffect(() => {
    if (!query.trim() || indexState !== "idle") return;
    const controller = new AbortController(); setIndexState("loading");
    buildIndex(controller.signal).then((index) => {
      indexRef.current = index.sections;
      setUnread({ unread: index.unread, total: index.total });
      // Nothing readable at all is a failed read, not an empty result set.
      setIndexState(index.unread === index.total ? "error" : "ready");
    }).catch((error: unknown) => { if (!(error instanceof DOMException && error.name === "AbortError")) setIndexState("error"); });
  }, [query, indexState]);

  useEffect(() => {
    setMobileOpen(false);
    setQuery("");
    setNavOverrides({});
    // A route change should start at the new page title instead of retaining
    // the old document's scroll offset. Keep fragment navigation intact.
    const changedPath = previousPathname.current !== pathname;
    previousPathname.current = pathname;
    if (changedPath && !window.location.hash) {
      window.scrollTo({ top: 0, left: 0, behavior: "auto" });
    }
  }, [pathname]);

  const results = useMemo(() => {
    const term = query.trim().toLowerCase(); if (!term || indexState !== "ready") return [];
    const tokens = term.split(/\s+/);
    return indexRef.current.map((section) => {
      const title = section.title.toLowerCase(), page = section.page.toLowerCase(), all = `${page} ${title} ${section.text}`.toLowerCase();
      return { ...section, score: tokens.reduce((n, token) => n + (title.includes(token) ? 5 : 0) + (page.includes(token) ? 3 : 0) + (all.includes(token) ? 1 : 0), 0) };
    }).filter((result) => result.score >= tokens.length).sort((a, b) => b.score - a.score).slice(0, 10);
  }, [query, indexState]);

  const isSectionLanding = Boolean(meta && DOCS_NAV.some((group) => group.label === meta.group && group.href === meta.href));

  // Called, not rendered as <Search />: declared inside the component, its
  // identity changes every render, so rendering it as an element remounts the
  // subtree on each keystroke -- the search input loses focus after one
  // character and open nav groups snap shut. Calling it keeps the markup
  // inline and the input mounted.
  const Search = ({ mobile = false }: { mobile?: boolean }) => <div className="docs-search-wrap">
    <label className="docs-visually-hidden" htmlFor={mobile ? "docs-search-mobile" : "docs-search"}>Search all documentation</label>
    <input id={mobile ? "docs-search-mobile" : "docs-search"} className="docs-search" type="search" placeholder="Search all documentation…" value={query} onChange={(event) => setQuery(event.target.value)} autoComplete="off" />
    {query && <div className="docs-search-results" role="region" aria-label="Search results" aria-live="polite">
      {indexState === "loading" && <div className="docs-search-state">Indexing documentation…</div>}
      {indexState === "error" && <div className="docs-search-state">
        {unknownText({ what: "The documentation index", says: "whether anything matches" })}{" "}
        <button type="button" onClick={() => setIndexState("idle")} style={retryStyle}>Try again</button>
      </div>}
      {indexState === "ready" && !results.length && unread.unread === 0 && <div className="docs-search-state">No matching sections</div>}
      {indexState === "ready" && unread.unread > 0 && <div className="docs-search-state">
        {unknownText({ what: `${unread.unread} of ${unread.total} documentation pages`, says: "whether they match" })}{" "}
        <button type="button" onClick={() => setIndexState("idle")} style={retryStyle}>Index again</button>
      </div>}
      {results.map((result) => <Link key={result.href} href={result.href} className="docs-search-result"><span>{result.title}</span><small>{result.page}</small><p>{excerpt(result.text, query)}</p></Link>)}
    </div>}
  </div>;

  // Keep section links visible independently from the disclosure button. Native
  // <details> hides every direct child other than <summary> while closed, which
  // made the section names disappear along with their page links.
  const Nav = ({ idPrefix }: { idPrefix: string }) => <nav aria-label="Documentation">{DOCS_NAV.map((group) => {
    const holdsCurrent = group.items.some((item) => item.href === pathname)
      || (group.sections ?? []).some((section) => section.items.some((item) => item.href === pathname));
    // The section name opens its landing page. The adjacent disclosure opens its
    // child pages; don't repeat the landing page as a second "Overview" link.
    const renderLink = (item: DocsItem) => <Link key={item.href} href={item.href} title={item.description} aria-current={item.href === pathname ? "page" : undefined} className={`docs-navlink${item.href === pathname ? " active" : ""}`}>{item.title}</Link>;
    const links = <>
      {group.items.filter((item) => item.href !== group.href).map(renderLink)}
      {(group.sections ?? []).map((section) => <div className="docs-navsection" key={section.label}>
        <div className="docs-navsection-label">{section.label}</div>
        {section.items.map(renderLink)}
      </div>)}
    </>;
    const expanded = navOverrides[group.label] ?? holdsCurrent;
    const panelId = `${idPrefix}-docs-nav-${slugify(group.label)}`;
    return <div className={`docs-navgroup docs-navgroup-linked${expanded ? " expanded" : ""}`} key={`${group.label}-${pathname}`}>
      <Link
        href={group.href}
        className={`docs-navgroup-label docs-navgroup-link${holdsCurrent ? " active" : ""}`}
        aria-current={pathname === group.href ? "page" : holdsCurrent ? "location" : undefined}
        onClick={(event) => {
          // On the section landing page, its heading doubles as the disclosure:
          // clicking it again collapses the children, and clicking it while
          // collapsed expands them. From a child page, the first click still
          // navigates to the section landing page.
          if (pathname === group.href || (holdsCurrent && !expanded)) {
            event.preventDefault();
            setNavOverrides((current) => ({ ...current, [group.label]: !expanded }));
            return;
          }
          if (!holdsCurrent) {
            setNavOverrides((current) => {
              const next = { ...current };
              delete next[group.label];
              return next;
            });
          }
        }}
      >
        {group.label}
      </Link>
      <button
        type="button"
        className="docs-navgroup-label docs-navgroup-toggle"
        aria-label={`${expanded ? "Collapse" : "Expand"} ${group.label} pages`}
        aria-expanded={expanded}
        aria-controls={panelId}
        onClick={() => setNavOverrides((current) => ({ ...current, [group.label]: !expanded }))}
      />
      <div className="docs-navgroup-contents" id={panelId} hidden={!expanded}>{links}</div>
    </div>;
  })}</nav>;

  const isEngineArchitecture = pathname.startsWith("/docs/engine/architecture");
  const isEngineCapabilities = pathname.startsWith("/docs/engine/capabilities");

  return <div className={`docs-root${isEngineArchitecture ? " docs-root-architecture" : ""}${isEngineCapabilities ? " docs-root-capabilities" : ""}`}>
    <a className="docs-skip" href="#docs-content">Skip to documentation</a>
    <header className="docs-mobile-header"><Link href="/docs" className="docs-section-title">Documentation</Link><button type="button" aria-expanded={mobileOpen} aria-controls="docs-mobile-panel" onClick={() => setMobileOpen((open) => !open)}>{mobileOpen ? "Close" : "Menu"}</button></header>
    {mobileOpen && <div className="docs-mobile-panel" id="docs-mobile-panel">{Search({ mobile: true })}{Nav({ idPrefix: "mobile" })}</div>}
    <div className="docs-grid">
      <aside className="docs-sidebar"><Link href="/docs" className="docs-section-title">Documentation</Link>{Search({})}{Nav({ idPrefix: "desktop" })}</aside>
      <main className="docs-main" id="docs-content">
        {meta && <div className="docs-context">
          <nav className="docs-breadcrumb" aria-label="Breadcrumb">
            <Link href="/docs">Docs</Link><span aria-hidden="true">/</span>
            {isSectionLanding ? <span aria-current="page">{meta.group}</span> : <>
              <span>{meta.group}</span><span aria-hidden="true">/</span><span aria-current="page">{meta.title}</span>
            </>}
          </nav>
          <div className="docs-page-meta">
            <span className={`status ${meta.status.toLowerCase()}`}>{meta.status}</span>
            {meta.lastVerified ? <span>Verified {meta.lastVerified}</span> : null}
          </div>
        </div>}
        <div className="docs-content" ref={contentRef}>{children}</div>
      </main>
      <aside className="docs-toc" aria-label="On this page">{toc.length > 0 && <><div className="docs-toc-label">On this page</div>{toc.map((item) => <a key={item.id} href={`#${item.id}`} className={`${item.level === 3 ? "lvl3" : ""}${activeId === item.id ? " active" : ""}`}>{item.text}</a>)}</>}</aside>
    </div>
  </div>;
}
