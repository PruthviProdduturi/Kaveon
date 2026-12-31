/**
 * NextAuth (Auth.js v5) — the independent sign-in for Kaveon.
 *
 * Same model as Forge's portal: OAuth only, no local username/password. Each
 * provider lights up automatically when its client id/secret are present in the
 * environment. Everything runs inside the Next.js app — no external gateway — so
 * Kaveon clones-and-runs and deploys standalone (Vercel / Container Apps).
 *
 * Providers: GitHub, Google, Microsoft Entra ID (work/school/personal).
 *
 * Required env: AUTH_SECRET (openssl rand -base64 32).
 * Optional per-provider env (see .env.example): GITHUB_ID/GITHUB_SECRET,
 * GOOGLE_ID/GOOGLE_SECRET, AUTH_MICROSOFT_ENTRA_ID_ID/_SECRET/_ISSUER.
 * AUTH_ADMIN_EMAILS (comma-separated) get the Admin role; everyone else Viewer.
 */

import NextAuth from "next-auth";
import GitHub from "next-auth/providers/github";
import Google from "next-auth/providers/google";
import MicrosoftEntraID from "next-auth/providers/microsoft-entra-id";
import Credentials from "next-auth/providers/credentials";
import { assignedEntraRole, grantedCatalogs, configuredEntraPublicClient, isEntraObjectId, verifyEntraAccessToken } from "./auth/verifyEntra";
import { sessionConfig } from "./auth/sessionConfig";
import { hasConfiguredSignInProvider } from "./auth/providerConfig";

const adminEmails = (process.env.AUTH_ADMIN_EMAILS ?? "")
  .split(",")
  .map((e) => e.trim().toLowerCase())
  .filter(Boolean);

// Administrators by provider username, for providers that have no object id
// to match on — GitHub names an account by `login`, not by an address.
//
// This was the literal list `["pruthviprodduturi"]`, so one person's GitHub
// handle granted Admin on every installation of Kaveon, including someone
// else's. It also made the two providers indistinguishable for testing: the
// same person signing in through GitHub and through Microsoft got Admin
// either way, so a Viewer path could not be exercised at all.
const adminUsernames = (process.env.AUTH_ADMIN_USERNAMES ?? "")
  .split(",")
  .map((name) => name.trim().toLowerCase())
  .filter(Boolean);
const managedEntra = process.env.KAVEON_ENTRA_APP_ROLES === "true";
const githubConfigured = !managedEntra && Boolean(process.env.GITHUB_ID && process.env.GITHUB_SECRET);
const googleConfigured = !managedEntra && Boolean(process.env.GOOGLE_ID && process.env.GOOGLE_SECRET);
const microsoftConfigured = Boolean(process.env.AUTH_MICROSOFT_ENTRA_ID_ID && process.env.AUTH_MICROSOFT_ENTRA_ID_SECRET);
const publicClientEnabled = process.env.KAVEON_ENTRA_PUBLIC_CLIENT === "true";

/** Whether this installation signs in with its local development identity.
 *
 *  Only when no real provider is configured at all, so an installation that
 *  has GitHub, Google or Entra set can never reach it. One constant, used both
 *  for the provider below and for the middleware's bypass, because the two
 *  disagreeing is the failure this fixes: `KAVEON_DEV_USER_EMAIL` already let
 *  a request past the middleware and already stamped the API proxy, but
 *  nothing ever created a session. So a laptop with no OAuth configured
 *  reached a sign-in wall it could not pass — the opposite of what
 *  docs/guides/self-hosting.md promises. */
function servesLoopbackOnly(url: string | undefined): boolean {
  // No address configured means nothing is being served to anyone else yet.
  if (!url) return true;
  try {
    const host = new URL(url).hostname.toLowerCase();
    return host === "localhost" || host === "127.0.0.1" || host === "::1" || host === "[::1]";
  } catch {
    // An address we cannot parse is not an address we can vouch for.
    return false;
  }
}

const localIdentityEnabled = !managedEntra && !hasConfiguredSignInProvider()
  && (process.env.NODE_ENV === "development" || process.env.KAVEON_LOCAL_MODE === "true")
  && Boolean(process.env.KAVEON_DEV_USER_EMAIL)
  // Bound to loopback. This provider mints an Admin session with no
  // credential of any kind, and `docker-compose.yml` ships
  // KAVEON_LOCAL_MODE=true with KAVEON_DEV_USER_EMAIL set and
  // NODE_ENV=production — so without this a deployment that published port
  // 3000 before configuring OAuth would hand an administrator session to
  // anyone who loaded the page. A deployment reachable at any other address
  // gets the sign-in wall instead, which is the correct answer for it.
  && servesLoopbackOnly(process.env.AUTH_URL);
const entraAdmins = new Set((process.env.AUTH_ENTRA_ADMIN_OBJECT_IDS ?? "")
  .split(",").map((value) => value.trim().toLowerCase()).filter(isEntraObjectId));

async function primaryVerifiedGithubEmail(accessToken?: string): Promise<string | null> {
  if (!accessToken) return null;
  try {
    const response = await fetch("https://api.github.com/user/emails", {
      headers: {
        Accept: "application/vnd.github+json",
        Authorization: `Bearer ${accessToken}`,
        "X-GitHub-Api-Version": "2022-11-28",
      },
      signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) return null;
    const emails = await response.json() as Array<{
      email?: string;
      primary?: boolean;
      verified?: boolean;
    }>;
    return emails.find((entry) => entry.primary && entry.verified)?.email ?? null;
  } catch {
    return null;
  }
}

function roleFor(email?: string | null, username?: string | null): "Admin" | "Viewer" {
  // A local Docker installation is a single-user development environment.
  // Keep it frictionless while preserving the hosted allowlist/RBAC model.
  if (process.env.KAVEON_LOCAL_MODE === "true") return "Admin";
  if (email && adminEmails.includes(email.toLowerCase())) return "Admin";
  if (username && adminUsernames.includes(username.toLowerCase())) return "Admin";
  return "Viewer";
}

export const { handlers, signIn, signOut, auth } = NextAuth({
  providers: [
    // The local development identity. No secret and no challenge, because
    // there is nothing to authenticate against: this is the single-user
    // installation the self-hosting guide describes, and it exists only when
    // no real provider does.
    ...(localIdentityEnabled ? [Credentials({
      id: "local-dev",
      name: process.env.KAVEON_DEV_USER_NAME || "Local Developer",
      credentials: {},
      async authorize() {
        const email = process.env.KAVEON_DEV_USER_EMAIL;
        if (!email) return null;
        const role = process.env.KAVEON_DEV_USER_ROLE === "Viewer" ? "Viewer" : "Admin";
        return {
          id: email,
          email,
          name: process.env.KAVEON_DEV_USER_NAME || "Local Developer",
          role,
        };
      },
    })] : []),
    ...(publicClientEnabled ? [Credentials({
      id: "entra-public",
      name: "Microsoft Entra ID",
      credentials: { token: { label: "token", type: "password" } },
      async authorize(credentials) {
        const token = typeof credentials?.token === "string" ? credentials.token : "";
        const identity = await verifyEntraAccessToken(token);
        if (!identity || (managedEntra && (!identity.role || !identity.email))) return null;
        return {
          id: identity.id,
          verifiedObjectId: identity.objectId,
          email: identity.email,
          name: identity.name,
          role: managedEntra ? identity.role : entraAdmins.has(identity.objectId) ? "Admin" : "Viewer",
          catalogClaims: identity.catalogs,
          entraPrincipal: "entra:" + identity.id,
          upstreamExpiresAt: identity.expiresAt,
        };
      },
    })] : []),
    ...(githubConfigured
      ? [GitHub({
          clientId: process.env.GITHUB_ID,
          clientSecret: process.env.GITHUB_SECRET,
          authorization: { params: { scope: "read:user user:email" } },
        })]
      : []),
    ...(googleConfigured
      ? [Google({ clientId: process.env.GOOGLE_ID, clientSecret: process.env.GOOGLE_SECRET })]
      : []),
    // Keep the confidential OAuth provider available as a compatibility path
    // when the browser public-client flow cannot complete (for example an
    // older Entra app registration that has only a Web redirect URI).
    ...(microsoftConfigured
      ? [
          MicrosoftEntraID({
            clientId: process.env.AUTH_MICROSOFT_ENTRA_ID_ID,
            clientSecret: process.env.AUTH_MICROSOFT_ENTRA_ID_SECRET,
            issuer: process.env.AUTH_MICROSOFT_ENTRA_ID_ISSUER || "https://login.microsoftonline.com/common/v2.0",
            authorization: { params: { prompt: "select_account" } },
          }),
        ]
      : []),
  ],
  pages: {
    signIn: "/login",
  },
  session: sessionConfig(publicClientEnabled || managedEntra),
  callbacks: {
    async signIn({ user, account }) {
      if (account?.provider !== "github" || user.email) return true;
      const email = await primaryVerifiedGithubEmail(account.access_token);
      if (!email) return false;
      user.email = email;
      return true;
    },
    // Attach a Kaveon role to the session token so the app can gate on it.
    jwt({ token, profile, user, account }) {
      // Which provider signed this session in.
      //
      // An installation can accept GitHub, Google and Microsoft at once, and
      // one person's address is often the same at more than one of them — so
      // the address alone does not say which identity is in use, and the two
      // can carry different roles. `account` is present only on the sign-in
      // itself, so it is recorded then and carried by the token afterwards.
      if (account?.provider) token.provider = account.provider;
      const upstreamExpiresAt = user && "upstreamExpiresAt" in user ? user.upstreamExpiresAt : undefined;
      if (typeof upstreamExpiresAt === "number") token.upstreamExpiresAt = upstreamExpiresAt;
      if (typeof token.upstreamExpiresAt === "number" && token.upstreamExpiresAt <= Date.now()) return null;
      const identityProfile = profile as {
        login?: string; email?: string; preferred_username?: string; oid?: string;
      } | undefined;
      const email = (token.email as string | undefined) ?? identityProfile?.email ?? identityProfile?.preferred_username;
      if (email) token.email = email;
      const username = identityProfile?.login ?? identityProfile?.preferred_username;
      // An Entra object id is the stable identity of an account; an email claim
      // is not. A guest in the tenant signs in with a `#EXT#` UPN rather than
      // the address they are known by, so matching on email alone gave the one
      // account AUTH_ENTRA_ADMIN_OBJECT_IDS names a Viewer role — and a Viewer
      // is shown none of the datasets that account owns, which reads as an
      // installation with no data in it rather than as a permissions problem.
      //
      // The credentials provider above has always honoured the object id. The
      // confidential provider did not, so the two flows disagreed about who
      // the same person was, and switching between them silently changed what
      // they could see.
      const entraObjectId = typeof identityProfile?.oid === "string" ? identityProfile.oid : undefined;
      if (managedEntra) {
        if (account?.provider === "microsoft-entra-id") {
          // Auth.js supplies this profile from the validated OIDC ID token.
          const claims = profile as { roles?: unknown; oid?: string; tid?: string; exp?: number } | undefined;
          const tenant = configuredEntraPublicClient()?.tenantId;
          const role = assignedEntraRole(claims?.roles);
          if (!tenant || claims?.tid !== tenant || !isEntraObjectId(claims.oid) || !role ||
              !email || !Number.isSafeInteger(claims.exp) || !claims.exp || claims.exp * 1000 <= Date.now()) return null;
          token.catalogClaims = grantedCatalogs(claims.roles);
          token.entraPrincipal = 'entra:' + tenant + ':' + claims.oid.toLowerCase();
          token.upstreamExpiresAt = claims.exp * 1000;
          token.role = role;
        } else if (account?.provider === "entra-public" && user && "entraPrincipal" in user && "role" in user) {
          token.catalogClaims = "catalogClaims" in user ? user.catalogClaims : [];
          token.entraPrincipal = user.entraPrincipal;
          token.role = user.role;
        }
        // Reject sessions issued before the switch, including local or other providers.
        if (!token.entraPrincipal || !token.upstreamExpiresAt || !token.role) return null;
      } else if (token.provider === "entra-public" || token.provider === "microsoft-entra-id") {
        // Only capture claims from the verified sign-in. Session updates
        // supply no identity. Re-evaluate membership on every JWT callback.
        const popup = token.provider === "entra-public";
        if (account) {
          const oid = popup
            ? (user && "verifiedObjectId" in user ? user.verifiedObjectId : undefined)
            : entraObjectId;
          token.verifiedObjectId = typeof oid === "string" && isEntraObjectId(oid)
            ? oid.toLowerCase() : null;
          token.verifiedUsername = popup ? null : identityProfile?.preferred_username ?? null;
        }
        // Old cookies have no verified identity to check against the list.
        // A fresh sign-in distinguishes them from providers that omit oid.
        if (token.verifiedObjectId === undefined && entraAdmins.size) return null;
        const allowed = typeof token.verifiedObjectId === "string" && entraAdmins.has(token.verifiedObjectId);
        token.role = allowed ? "Admin" : popup ? "Viewer"
          : roleFor(email, typeof token.verifiedUsername === "string" ? token.verifiedUsername : undefined);
      } else if (profile) {
        token.role = roleFor(email, username);
      } else if (user && "role" in user) {
        token.role = user.role as string;
      }
      return token;
    },
    session({ session, token }) {
      if (session.user) {
        (session.user as { role?: string }).role = (token.role as string) ?? "Viewer";
        (session.user as { catalogClaims?: string[] }).catalogClaims = token.catalogClaims as string[] | undefined;
        (session.user as { entraPrincipal?: string }).entraPrincipal = token.entraPrincipal as string | undefined;
        (session.user as { provider?: string }).provider = token.provider as string | undefined;
      }
      return session;
    },
    // Route protection lives in middleware.ts; keep everything else signed-in.
    authorized({ auth: session, request: { nextUrl } }) {
      // Local-dev bypass — mirrors the API proxy. Container local mode must be
      // opted into explicitly; hosted deployments leave KAVEON_LOCAL_MODE unset.
      if (localIdentityEnabled) {
        return true;
      }
      const isLoggedIn = !!session?.user;
      const isLoginPage = nextUrl.pathname === "/login";
      if (isLoginPage) return true;
      if (!isLoggedIn) {
        // Carry the requested page so the sign-in screen can return to it.
        const login = new URL("/login", nextUrl);
        login.searchParams.set("callbackUrl", nextUrl.pathname + nextUrl.search);
        return Response.redirect(login);
      }
      return true;
    },
  },
});
