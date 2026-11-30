"use client";

import { useEffect, type MouseEvent } from "react";
import Link from "next/link";
import { usePathname } from "next/navigation";
import { KaveonWordmark } from "./KaveonMark";
import { OpenKaveon } from "./OpenKaveon";
import styles from "./PublicHeader.module.css";

type PublicHeaderProps = {
  active?: "about" | "docs";
  /** Optional brand-click handler. The About page uses it to return its own scroll container to the top. */
  onBrandClick?: (event: MouseEvent<HTMLAnchorElement>) => void;
};

export function PublicHeader({ active, onBrandClick }: PublicHeaderProps) {
  const isAbout = active === "about";
  const pathname = usePathname();

  useEffect(() => {
    const root = document.documentElement;
    const about = pathname === "/";
    const docs = pathname === "/docs" || pathname.startsWith("/docs/");
    const theme = root.getAttribute("data-theme") || "dark";
    root.toggleAttribute("data-kaveon-public", about);
    root.toggleAttribute("data-kaveon-docs", docs);
    root.style.background = about || (docs && theme === "dark")
      ? "#0a0a0a"
      : theme === "dark" ? "#171717" : "#f5f5f7";
    return () => {
      root.removeAttribute("data-kaveon-public");
      root.removeAttribute("data-kaveon-docs");
      const currentTheme = root.getAttribute("data-theme") || "dark";
      root.style.background = currentTheme === "dark" ? "#171717" : "#f5f5f7";
    };
  }, [pathname]);

  return (
    <header
      className={`${styles.header} ${styles.aboutHeader} ${isAbout ? "" : styles.docsHeader}`}
      style={{ background: "#0a0a0a", borderBottom: "none" }}
    >
      <Link
        href="/"
        className={styles.brand}
        aria-label={isAbout ? "Kaveon, back to top" : "Kaveon home"}
        onClick={onBrandClick}
      >
        <KaveonWordmark height={30} />
      </Link>
      <nav className={`${styles.nav} ${styles.aboutNav}`} aria-label="Kaveon">
        {isAbout ? (
          <a href="#features" className={`${styles.link} ${styles.aboutSectionLink}`}>Features</a>
        ) : (
          <Link href="/" className={styles.link}>About</Link>
        )}
        <Link href="/docs" className={`${styles.link} ${active === "docs" ? styles.active : ""}`} aria-current={active === "docs" ? "page" : undefined}>Docs</Link>
        <a href="https://github.com/PruthviProdduturi/Kaveon" target="_blank" rel="noopener noreferrer" className={`${styles.link} ${styles.github}`}>GitHub</a>
        <OpenKaveon className={styles.launch} />
      </nav>
    </header>
  );
}
