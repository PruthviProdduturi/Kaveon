"""
Kaveon database connection pool.

Direct port of the Flask proxy's FabricSQLConnection + ConnectionPool classes.
All DB calls now live in-process — no HTTP hop to a sidecar.

Key design decisions preserved from the proxy:
  - Single shared DefaultAzureCredential (token cache is shared, no auth storms)
  - Queue-based thread-safe pool (FastAPI sync handlers run in threadpool)
  - Retry-once on 08S01 / 10054 (stale pooled socket, not a real failure)
  - Large integer -> string conversion (JavaScript MAX_SAFE_INTEGER boundary)
  - datetime -> ISO string (no timezone conversion, matches SQL Server storage)
"""

import os
import re
import struct
import json
import math
import time
import pyodbc
from contextlib import contextmanager
from datetime import datetime, date
from queue import Queue, Empty
from threading import Event, Lock, Thread
from typing import Any, Dict, List, Optional
from urllib.parse import urlparse, unquote, parse_qs

from azure.identity import DefaultAzureCredential
from fastapi.responses import JSONResponse

from config import settings

# ── Shared Azure credential singleton ─────────────────────────────────────────
# One instance shared across ALL pool connections.
# DefaultAzureCredential caches tokens internally — sharing it prevents
# multiple concurrent auth requests on a cold-pool connection storm.
_azure_credential: DefaultAzureCredential = DefaultAzureCredential()

class TokenAuthError(Exception):
    """Raised when Azure AD token acquisition fails — signals a 401 to callers."""


SQL_COPT_SS_ACCESS_TOKEN = 1256
TOKEN_URL = "https://database.windows.net/.default"
OSSRDBMS_TOKEN_URL = "https://ossrdbms-aad.database.windows.net/.default"

# JavaScript MAX_SAFE_INTEGER = 2^53 − 1
_MAX_SAFE_INTEGER = 9_007_199_254_740_991


@contextmanager
def _cancel_on_event(cancel_event, cancel):
    """Run a driver cancellation callback only while its query is active.

    A watcher that waits directly on ``cancel_event`` and then sets that event
    during normal cleanup can cancel a just-finished cursor (or the next query
    after its connection is returned to the pool). ``finished`` and the lock
    make normal completion win that race and let the watcher exit without
    modifying the caller's cancellation signal.
    """
    if cancel_event is None:
        yield
        return

    finished = Event()
    active_lock = Lock()
    active = True

    def watch():
        nonlocal active
        while not finished.wait(0.025):
            if not cancel_event.is_set():
                continue
            with active_lock:
                if active:
                    try:
                        cancel()
                    except Exception:
                        pass
            return

    watcher = Thread(target=watch, name="kaveon-source-cancel", daemon=True)
    watcher.start()
    try:
        if cancel_event.is_set():
            raise RuntimeError("Query cancelled")
        yield
    finally:
        with active_lock:
            active = False
        finished.set()
        watcher.join(timeout=1)


def _safe(value: Any) -> Any:
    """Coerce large ints and datetimes to JSON-safe types."""
    if isinstance(value, int) and abs(value) > _MAX_SAFE_INTEGER:
        return str(value)
    if isinstance(value, (datetime, date)):
        return value.isoformat()
    return value


def _get_ossrdbms_token() -> tuple:
    """
    Obtain an Azure AD access token for Azure Database for PostgreSQL / MySQL.
    Returns (token_str, username) where username is the AAD identity's OID —
    no credentials are stored; authentication is entirely via Managed Identity.
    """
    import base64 as _b64
    import json as _json

    token_response = _azure_credential.get_token(OSSRDBMS_TOKEN_URL)
    token = token_response.token

    # Decode JWT payload (no signature verification needed — we just issued it)
    parts = token.split(".")
    if len(parts) >= 2:
        padding = 4 - len(parts[1]) % 4
        try:
            payload = _json.loads(_b64.urlsafe_b64decode(parts[1] + "=" * padding))
            # UPN for user identities; OID for managed / service-principal identities
            username = (
                payload.get("upn")
                or payload.get("preferred_username")
                or payload.get("unique_name")
                or payload.get("oid")
                or ""
            )
        except Exception:
            username = ""
    else:
        username = ""

    return token, username


# ── JSON helpers ──────────────────────────────────────────────────────────────

def _serialize(obj: Any) -> Any:
    """Custom JSON serializer: datetime -> ISO string, large int -> string."""
    if isinstance(obj, (datetime, date)):
        return obj.isoformat()
    if isinstance(obj, int) and abs(obj) > _MAX_SAFE_INTEGER:
        return str(obj)
    raise TypeError(f"Object of type {type(obj)} is not JSON serializable")


class LargeIntResponse(JSONResponse):
    """
    FastAPI response class that:
      - Serialises datetime objects as ISO strings (no TZ conversion)
      - Converts integers outside JS Number.MAX_SAFE_INTEGER to strings
    Set as the app's default_response_class in main.py.
    """

    def render(self, content: Any) -> bytes:
        return json.dumps(content, default=_serialize, ensure_ascii=False).encode("utf-8")


# ── Helpers ───────────────────────────────────────────────────────────────────

def mask_endpoint(endpoint: str) -> str:
    if not endpoint:
        return "(none)"
    parts = endpoint.split("-", 1)
    if len(parts) == 2:
        return f"***-{parts[1]}"
    if "." in endpoint:
        return f"***.{endpoint.split('.', 1)[1]}"
    return "***"


def is_connection_error(e: Exception) -> bool:
    """True for transient errors on a stale pooled socket (ODBC + Postgres/MySQL).

    Neon/serverless Postgres closes idle connections, so we must recognise
    psycopg2/pymysql 'connection already closed' style errors and retry with a
    fresh connection.
    """
    msg = str(e).lower()
    patterns = (
        "08s01", "10054", "communication link failure",       # MSSQL / ODBC
        "connection already closed", "server closed the connection",
        "ssl connection has been closed", "connection not open",
        "terminating connection", "consuming input failed",   # psycopg2
        "could not connect", "connection reset", "eof detected",  # psycopg2 transient
        "lost connection", "mysql server has gone away", "broken pipe",  # pymysql
    )
    if any(p in msg for p in patterns):
        return True
    # psycopg2/psycopg raise these classes for transient socket/protocol failures.
    return e.__class__.__name__ in ("OperationalError", "InterfaceError")


# ── Dialect adaptation ─────────────────────────────────────────────────────────
# Chart/dataset SQL is generated in T-SQL (SQL Server). When a data source is
# PostgreSQL or MySQL we translate the common idioms so those queries run there.
# Idempotent — safe to apply more than once (a second pass finds nothing to change).

def adapt_sql(sql: str, db_type: str) -> str:
    """Translate T-SQL idioms to the target dialect (postgresql / mysql)."""
    if db_type in ("fabric_sql", "azure_sql", ""):
        return sql

    sql = re.sub(r"\bdbo\.", "", sql, flags=re.IGNORECASE)

    # SELECT [DISTINCT] TOP N / TOP (@x) → … LIMIT N  (keep DISTINCT if present)
    top_match = re.search(r"\bSELECT\s+(DISTINCT\s+)?TOP\s+\(?([^\s)]+)\)?\b", sql, re.IGNORECASE)
    if top_match:
        distinct = top_match.group(1) or ""
        n = top_match.group(2)
        sql = re.sub(r"\bSELECT\s+(?:DISTINCT\s+)?TOP\s+\(?[^\s)]+\)?\s*",
                     f"SELECT {distinct}", sql, count=1, flags=re.IGNORECASE)
        sql = sql.rstrip().rstrip(";") + f" LIMIT {n}"

    sql = re.sub(r"\bGET(?:UTC)?DATE\(\)", "NOW()", sql, flags=re.IGNORECASE)
    sql = re.sub(r"\bISNULL\(", "COALESCE(", sql, flags=re.IGNORECASE)
    # T-SQL string types → portable types (NVARCHAR(MAX)/VARCHAR(MAX) → TEXT; NVARCHAR(n) → VARCHAR(n))
    sql = re.sub(r"\b(?:N)?VARCHAR\s*\(\s*MAX\s*\)", "TEXT", sql, flags=re.IGNORECASE)
    sql = re.sub(r"\bNVARCHAR\b", "VARCHAR", sql, flags=re.IGNORECASE)

    # [ident] → "ident" (PostgreSQL) or `ident` (MySQL)
    if db_type == "postgresql":
        sql = re.sub(r"\[([^\]]+)\]", r'"\1"', sql)
    elif db_type == "mysql":
        sql = re.sub(r"\[([^\]]+)\]", r"`\1`", sql)

    return sql


# ── Data source connection info ────────────────────────────────────────────────

def _map_ds_type(raw: Optional[str]) -> str:
    """Map a data_sources.type label to an internal db_type."""
    t = (raw or "").strip().lower()
    if t == "trino":
        raise ValueError("Trino connections are coming soon")
    if "postgre" in t:
        return "postgresql"
    if "mysql" in t or "mariadb" in t:
        return "mysql"
    if "star" in t:            # StarRocks speaks the MySQL protocol
        return "mysql"
    return "fabric_sql"        # Fabric SQL / Azure SQL (default)


def parse_db_url(conn: str) -> Dict[str, Any]:
    """Parse a PostgreSQL/MySQL connection URL into parts.

    Accepts e.g. postgresql://user:pass@host:5432/db?sslmode=require
    (the format Neon/Supabase give you). Returns host/port/user/password/sslmode/database.
    """
    conn = (conn or "").strip()
    out: Dict[str, Any] = {"host": "", "port": 0, "user": "", "password": "", "sslmode": "", "database": ""}
    if not conn:
        return out
    # Normalise scheme so urlparse populates netloc
    normalized = re.sub(r"^(postgres(ql)?|mysql)\+?\w*://", "scheme://", conn, flags=re.IGNORECASE)
    if "://" not in normalized:
        normalized = "scheme://" + normalized
    u = urlparse(normalized)
    out["host"] = u.hostname or ""
    out["port"] = u.port or 0
    out["user"] = unquote(u.username) if u.username else ""
    out["password"] = unquote(u.password) if u.password else ""
    out["database"] = (u.path or "").lstrip("/")
    q = parse_qs(u.query or "")
    if "sslmode" in q:
        out["sslmode"] = q["sslmode"][0]
    return out


# ── FabricSQLConnection ───────────────────────────────────────────────────────

class FabricSQLConnection:
    """Single pyodbc connection to a Fabric SQL / Azure SQL endpoint."""

    def __init__(self, server: str, database: str):
        self.server = server
        self.database = database
        self.connection: Optional[pyodbc.Connection] = None
        self.in_use: bool = False
        self.last_used: float = time.time()

    def _try_token_auth(self) -> bool:
        try:
            token_response = _azure_credential.get_token(TOKEN_URL)
            token_bytes = token_response.token.encode("UTF-16-LE")
            token_struct = struct.pack(f"<I{len(token_bytes)}s", len(token_bytes), token_bytes)

            trust_cert = "yes" if settings.SQL_TRUST_SERVER_CERT else "no"
            conn_str = (
                "DRIVER={ODBC Driver 18 for SQL Server};"
                f"SERVER={self.server};"
                f"DATABASE={self.database};"
                "Encrypt=yes;"
                f"TrustServerCertificate={trust_cert};"
                "Connection Timeout=60;"
            )
            self.connection = pyodbc.connect(
                conn_str, attrs_before={SQL_COPT_SS_ACCESS_TOKEN: token_struct}
            )
            cursor = self.connection.cursor()
            cursor.execute("SELECT 1")
            cursor.fetchone()
            cursor.close()
            print(f"[Pool] Connected -> {self.database}")
            return True
        except Exception as e:
            print(f"[Pool] Token auth failed: {e}")
            return False

    def connect(self):
        if self.connection:
            return
        if not self._try_token_auth():
            raise TokenAuthError(
                f"Failed to connect to {self.server}/{self.database}: "
                "Azure AD token authentication failed"
            )

    def execute_query(self, sql: str, params: Optional[list] = None, max_rows: Optional[int] = None) -> Dict[str, Any]:
        """Execute SQL and return {columns, rows, rows_objects, row_count}."""
        self.connect()
        cursor = self.connection.cursor()
        if params:
            cursor.execute(sql, params)
        else:
            cursor.execute(sql)

        sql_upper = sql.strip().upper()
        is_modification = sql_upper.startswith(("INSERT", "UPDATE", "DELETE", "MERGE"))

        if cursor.description:
            columns = [col[0] for col in cursor.description]

            rows_arrays, rows_objects, truncated = _collect_rows(cursor, columns, max_rows)

            cursor.close()
            if is_modification:
                self.connection.commit()

            return {
                "columns": columns,
                "rows": rows_arrays,
                "rows_objects": rows_objects,
                "row_count": len(rows_arrays),
                "truncated": truncated,
            }
        else:
            row_count = cursor.rowcount
            cursor.close()
            self.connection.commit()
            return {"columns": [], "rows": [], "rows_objects": [], "row_count": row_count}

    def execute_query_cancellable(
        self, sql: str, params: Optional[list] = None, cancel_event=None, max_rows: Optional[int] = None
    ) -> Dict[str, Any]:
        """Execute SQL and cancel the active ODBC cursor when requested."""
        self.connect()
        cursor = self.connection.cursor()
        try:
            with _cancel_on_event(cancel_event, cursor.cancel):
                if params:
                    cursor.execute(sql, params)
                else:
                    cursor.execute(sql)

                sql_upper = sql.strip().upper()
                is_modification = sql_upper.startswith(("INSERT", "UPDATE", "DELETE", "MERGE"))

                if cursor.description:
                    columns = [col[0] for col in cursor.description]
                    rows_arrays, rows_objects, truncated = _collect_rows(cursor, columns, max_rows)
                    if is_modification:
                        self.connection.commit()
                    return {"columns": columns, "rows": rows_arrays, "rows_objects": rows_objects, "row_count": len(rows_arrays), "truncated": truncated}
                row_count = cursor.rowcount
                self.connection.commit()
                return {"columns": [], "rows": [], "rows_objects": [], "row_count": row_count}
        finally:
            try:
                cursor.close()
            except Exception:
                pass

    def get_tables(self) -> List[Dict[str, str]]:
        sql = """
            SELECT TABLE_SCHEMA as [schema], TABLE_NAME as [name]
            FROM INFORMATION_SCHEMA.TABLES
            WHERE TABLE_TYPE = 'BASE TABLE'
            ORDER BY TABLE_SCHEMA, TABLE_NAME
        """
        result = self.execute_query(sql)
        return result["rows_objects"]

    def get_table_columns(self, schema: str, table_name: str) -> List[Dict[str, Any]]:
        sql = """
            SELECT
                COLUMN_NAME as [name],
                DATA_TYPE as [dataType],
                IS_NULLABLE as [isNullable],
                CHARACTER_MAXIMUM_LENGTH as [maxLength]
            FROM INFORMATION_SCHEMA.COLUMNS
            WHERE TABLE_SCHEMA = ?
                AND TABLE_NAME = ?
            ORDER BY ORDINAL_POSITION
        """
        result = self.execute_query(sql, [schema, table_name])
        return result["rows_objects"]

    def close(self):
        if self.connection:
            try:
                self.connection.close()
            except Exception:
                pass
            self.connection = None


# ── PostgreSQLConnection ──────────────────────────────────────────────────────

class PostgreSQLConnection:
    """Single psycopg2 connection to PostgreSQL.

    Auth precedence: explicit user/password (data sources, e.g. a registered Neon
    source) → METADATA_USER/PASSWORD env (metadata DB) → Azure AD Managed Identity.
    """

    def __init__(self, host: str, port: int, database: str,
                 user: str = "", password: str = "", sslmode: str = ""):
        self.host = host
        self.port = port or 5432
        self.database = database
        self.user = user
        self.password = password
        self.sslmode = sslmode
        self.connection = None
        self.in_use: bool = False
        self.last_used: float = time.time()

    def connect(self):
        if self.connection:
            return
        import os as _os
        import psycopg2
        user = self.user or _os.environ.get("METADATA_USER") or settings.METADATA_USER
        password = self.password or _os.environ.get("METADATA_PASSWORD") or settings.METADATA_PASSWORD
        if user and password:
            # Standard username/password auth — Neon, Supabase, self-hosted PG.
            sslmode = self.sslmode or _os.environ.get("METADATA_SSLMODE") or settings.METADATA_SSLMODE or "require"
            self.connection = psycopg2.connect(
                host=self.host, port=self.port, dbname=self.database,
                user=user, password=password,
                sslmode=sslmode, connect_timeout=30,
                keepalives=1, keepalives_idle=30,
                keepalives_interval=10, keepalives_count=5,
            )
        else:
            # Azure Entra Managed Identity (Azure Database for PostgreSQL).
            # The Postgres role to authenticate as is the configured user — the
            # pgaadauth role mapped to the app's managed identity (e.g. kaveon_api)
            # — falling back to the token's own principal name. The token is the
            # password. No secret is stored anywhere.
            token, token_user = _get_ossrdbms_token()
            aad_user = self.user or _os.environ.get("METADATA_USER") or settings.METADATA_USER or token_user
            self.connection = psycopg2.connect(
                host=self.host, port=self.port, dbname=self.database,
                user=aad_user, password=token,
                sslmode="require", connect_timeout=30,
                keepalives=1, keepalives_idle=30,
                keepalives_interval=10, keepalives_count=5,
            )
        # autocommit avoids a failed statement poisoning the pooled connection
        # ("current transaction is aborted") — important for serverless Postgres.
        self.connection.autocommit = True
        print(f"[Pool] Connected (PostgreSQL) -> {self.database}")

    def execute_query(self, sql: str, params: Optional[list] = None, max_rows: Optional[int] = None) -> Dict[str, Any]:
        self.connect()
        cursor = self.connection.cursor()
        # Only pass params when present — an empty sequence still makes the driver
        # perform %-interpolation, which breaks any literal '%' (e.g. a "% Affected"
        # column alias) with "not enough arguments for format string".
        if params:
            cursor.execute(sql, params)
        else:
            cursor.execute(sql)
        sql_upper = sql.strip().upper()
        is_modification = sql_upper.startswith(("INSERT", "UPDATE", "DELETE", "MERGE"))

        if cursor.description:
            columns = [col[0] for col in cursor.description]
            rows_arrays, rows_objects, truncated = _collect_rows(cursor, columns, max_rows)
            cursor.close()
            if is_modification:
                self.connection.commit()
            return {"columns": columns, "rows": rows_arrays, "rows_objects": rows_objects, "row_count": len(rows_arrays), "truncated": truncated}
        else:
            row_count = cursor.rowcount
            cursor.close()
            self.connection.commit()
            return {"columns": [], "rows": [], "rows_objects": [], "row_count": row_count}

    def execute_query_cancellable(
        self, sql: str, params: Optional[list] = None, cancel_event=None, max_rows: Optional[int] = None
    ) -> Dict[str, Any]:
        """Execute SQL and cancel the active PostgreSQL command on request."""
        self.connect()
        cursor = self.connection.cursor()
        try:
            with _cancel_on_event(cancel_event, self.connection.cancel):
                if params:
                    cursor.execute(sql, params)
                else:
                    cursor.execute(sql)
                sql_upper = sql.strip().upper()
                is_modification = sql_upper.startswith(("INSERT", "UPDATE", "DELETE", "MERGE"))

                if cursor.description:
                    columns = [col[0] for col in cursor.description]
                    rows_arrays, rows_objects, truncated = _collect_rows(cursor, columns, max_rows)
                    if is_modification:
                        self.connection.commit()
                    return {"columns": columns, "rows": rows_arrays, "rows_objects": rows_objects, "row_count": len(rows_arrays), "truncated": truncated}
                row_count = cursor.rowcount
                cursor.close()
                self.connection.commit()
                return {"columns": [], "rows": [], "rows_objects": [], "row_count": row_count}
        finally:
            try:
                cursor.close()
            except Exception:
                pass

    def get_tables(self) -> List[Dict[str, str]]:
        result = self.execute_query("""
            SELECT table_schema AS "schema", table_name AS "name"
            FROM information_schema.tables
            WHERE table_type = 'BASE TABLE'
              AND table_schema NOT IN ('pg_catalog', 'information_schema')
            ORDER BY table_schema, table_name
        """)
        return result["rows_objects"]

    def get_table_columns(self, schema: str, table_name: str) -> List[Dict[str, Any]]:
        result = self.execute_query("""
            SELECT column_name AS "name", data_type AS "dataType",
                   is_nullable AS "isNullable", character_maximum_length AS "maxLength"
            FROM information_schema.columns
            WHERE table_schema = %s AND table_name = %s
            ORDER BY ordinal_position
        """, [schema, table_name])
        return result["rows_objects"]

    def close(self):
        if self.connection:
            try:
                self.connection.close()
            except Exception:
                pass
            self.connection = None


# ── MySQLConnection ───────────────────────────────────────────────────────────

class MySQLConnection:
    """Single PyMySQL connection to MySQL.

    Auth precedence: explicit user/password (data sources) → METADATA_USER/PASSWORD
    env (metadata DB) → Azure AD Managed Identity.
    """

    def __init__(self, host: str, port: int, database: str,
                 user: str = "", password: str = "", sslmode: str = ""):
        self.host = host
        self.port = port or 3306
        self.database = database
        self.user = user
        self.password = password
        self._active_user = ""
        self._active_password = ""
        self.connection = None
        self.in_use: bool = False
        self.last_used: float = time.time()

    def connect(self):
        if self.connection:
            return
        import os as _os
        import pymysql
        user = self.user or _os.environ.get("METADATA_USER") or settings.METADATA_USER
        password = self.password or _os.environ.get("METADATA_PASSWORD") or settings.METADATA_PASSWORD
        if user and password:
            # Standard username/password auth — PlanetScale, self-hosted MySQL.
            self.connection = pymysql.connect(
                host=self.host, port=self.port, database=self.database,
                user=user, password=password,
                charset="utf8mb4", connect_timeout=30,
                ssl={"ssl": {}}, autocommit=True,
                cursorclass=pymysql.cursors.Cursor,
            )
        else:
            # Azure AD Managed Identity (Azure Database for MySQL).
            token, username = _get_ossrdbms_token()
            self.connection = pymysql.connect(
                host=self.host, port=self.port, database=self.database,
                user=username, password=token,
                charset="utf8mb4", connect_timeout=30,
                ssl={"ssl": {}}, autocommit=True,
                cursorclass=pymysql.cursors.Cursor,
            )
            user, password = username, token
        self._active_user = user
        self._active_password = password
        print(f"[Pool] Connected (MySQL) -> {self.database}")

    def execute_query(self, sql: str, params: Optional[list] = None, max_rows: Optional[int] = None) -> Dict[str, Any]:
        self.connect()
        cursor = self.connection.cursor()
        # Only pass params when present — an empty sequence still makes the driver
        # perform %-interpolation, which breaks any literal '%' (e.g. a "% Affected"
        # column alias) with "not enough arguments for format string".
        if params:
            cursor.execute(sql, params)
        else:
            cursor.execute(sql)
        sql_upper = sql.strip().upper()
        is_modification = sql_upper.startswith(("INSERT", "UPDATE", "DELETE", "MERGE"))

        if cursor.description:
            columns = [col[0] for col in cursor.description]
            rows_arrays, rows_objects, truncated = _collect_rows(cursor, columns, max_rows)
            cursor.close()
            if is_modification:
                self.connection.commit()
            return {"columns": columns, "rows": rows_arrays, "rows_objects": rows_objects, "row_count": len(rows_arrays), "truncated": truncated}
        else:
            row_count = cursor.rowcount
            cursor.close()
            self.connection.commit()
            return {"columns": [], "rows": [], "rows_objects": [], "row_count": row_count}

    def execute_query_cancellable(
        self, sql: str, params: Optional[list] = None, cancel_event=None, max_rows: Optional[int] = None
    ) -> Dict[str, Any]:
        """Run a MySQL-compatible query and best-effort cancel it with KILL QUERY."""
        if cancel_event is not None and cancel_event.is_set():
            raise RuntimeError("Query cancelled")
        self.connect()
        thread_id = int(self.connection.thread_id())
        cursor = self.connection.cursor()

        def cancel():
            import pymysql

            killer = pymysql.connect(
                host=self.host, port=self.port, database=self.database,
                user=self._active_user, password=self._active_password,
                charset="utf8mb4", connect_timeout=10,
                ssl={"ssl": {}}, autocommit=True,
                cursorclass=pymysql.cursors.Cursor,
            )
            try:
                kill_cursor = killer.cursor()
                try:
                    kill_cursor.execute(f"KILL QUERY {thread_id}")
                finally:
                    kill_cursor.close()
            finally:
                killer.close()

        try:
            with _cancel_on_event(cancel_event, cancel):
                if params:
                    cursor.execute(sql, params)
                else:
                    cursor.execute(sql)
                is_modification = sql.strip().upper().startswith(
                    ("INSERT", "UPDATE", "DELETE", "MERGE")
                )
                if cursor.description:
                    columns = [col[0] for col in cursor.description]
                    rows_arrays, rows_objects, truncated = _collect_rows(
                        cursor, columns, max_rows,
                    )
                    if is_modification:
                        self.connection.commit()
                    return {
                        "columns": columns, "rows": rows_arrays,
                        "rows_objects": rows_objects,
                        "row_count": len(rows_arrays), "truncated": truncated,
                    }
                row_count = cursor.rowcount
                self.connection.commit()
                return {"columns": [], "rows": [], "rows_objects": [], "row_count": row_count}
        finally:
            try:
                cursor.close()
            except Exception:
                pass

    def get_tables(self) -> List[Dict[str, str]]:
        result = self.execute_query("""
            SELECT table_schema AS `schema`, table_name AS `name`
            FROM information_schema.tables
            WHERE table_type = 'BASE TABLE' AND table_schema = %s
            ORDER BY table_name
        """, [self.database])
        return result["rows_objects"]

    def get_table_columns(self, schema: str, table_name: str) -> List[Dict[str, Any]]:
        result = self.execute_query("""
            SELECT column_name AS `name`, data_type AS `dataType`,
                   is_nullable AS `isNullable`, character_maximum_length AS `maxLength`
            FROM information_schema.columns
            WHERE table_schema = %s AND table_name = %s
            ORDER BY ordinal_position
        """, [schema, table_name])
        return result["rows_objects"]

    def close(self):
        if self.connection:
            try:
                self.connection.close()
            except Exception:
                pass
            self.connection = None


# ── ConnectionPool ────────────────────────────────────────────────────────────

class ConnectionPool:
    """Thread-safe connection pool backed by a Queue. Supports all DB types."""

    def __init__(
        self, endpoint: str, database: str, pool_size: int = 10,
        db_type: str = "fabric_sql",
        host: str = "", port: int = 0,
        user: str = "", password: str = "", sslmode: str = "",
    ):
        self.endpoint = endpoint
        self.database = database
        self.pool_size = pool_size
        self.db_type = db_type
        self.host = host
        self.port = port
        self.user = user
        self.password = password
        self.sslmode = sslmode
        self.available: Queue = Queue(maxsize=pool_size)
        self.all_connections: List[Any] = []
        self.lock = Lock()
        print(f"[Pool] Created pool for {database} ({db_type}, max={pool_size})")

    def _create_connection(self) -> Any:
        if self.db_type in ("fabric_sql", "azure_sql"):
            return FabricSQLConnection(self.endpoint, self.database)
        if self.db_type == "postgresql":
            return PostgreSQLConnection(self.host, self.port, self.database,
                                        self.user, self.password, self.sslmode)
        if self.db_type == "mysql":
            return MySQLConnection(self.host, self.port, self.database,
                                   self.user, self.password, self.sslmode)
        raise ValueError(f"Unsupported db_type: {self.db_type}")

    def get_connection(self, cancel_event=None) -> Any:
        if cancel_event is not None and cancel_event.is_set():
            raise RuntimeError("Query cancelled")
        try:
            conn = self.available.get(block=False)
            conn.in_use = True
            conn.last_used = time.time()
            return conn
        except Empty:
            pass

        with self.lock:
            if len(self.all_connections) < self.pool_size:
                conn = self._create_connection()
                self.all_connections.append(conn)
                conn.in_use = True
                conn.last_used = time.time()
                return conn

        # Pool full — wait up to 30 s, checking cancellation while queued.
        deadline = time.monotonic() + 30
        while True:
            if cancel_event is not None and cancel_event.is_set():
                raise RuntimeError("Query cancelled")
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise Exception(f"Timeout waiting for connection to {self.database}")
            try:
                conn = self.available.get(block=True, timeout=min(0.1, remaining))
                conn.in_use = True
                conn.last_used = time.time()
                return conn
            except Empty:
                continue

    def return_connection(self, conn: Any):
        if conn and conn.connection:
            conn.in_use = False
            conn.last_used = time.time()
            try:
                self.available.put(conn, block=False)
            except Exception:
                pass

    def discard_connection(self, conn: Any):
        """Remove a dead connection — never recycle a stale socket."""
        with self.lock:
            try:
                self.all_connections.remove(conn)
            except ValueError:
                pass
        try:
            conn.close()
        except Exception:
            pass

    def close_all(self):
        with self.lock:
            for conn in self.all_connections:
                conn.close()
            self.all_connections.clear()
            while not self.available.empty():
                try:
                    self.available.get(block=False)
                except Empty:
                    break


# ── Global pool registry ──────────────────────────────────────────────────────

_pools: Dict[str, ConnectionPool] = {}
_pool_lock = Lock()
# Registered sources are kept apart from the deployment's metadata pools. A
# source label (or physical database name) must never alias an internal pool.
_registered_pools: Dict[str, tuple[str, ConnectionPool]] = {}


class UnknownDataSource(Exception):
    """No registered source answers to this name.

    Distinct from a connection failure: nothing was attempted, because the
    registry has no active source with this database name or id. Routers turn
    it into a 400 naming the database, since the caller asked for something
    that does not exist rather than something that is broken.
    """


# The prefix `services.credentials` uses to recognise a Key Vault reference.
# Named here rather than imported at module scope because `credentials` is
# imported lazily inside the resolvers to keep this module importable without
# a keyring.
KEY_VAULT_ENVELOPE = "kaveon:keyvault:v1:"


def _live_meta_db() -> str:
    """Return the current metadata database name from os.environ (kept live by
    main.py lifespan and config update endpoints) with fallback to the frozen
    settings object for deployments that don't use .env files."""
    import os as _os
    return _os.environ.get("METADATA_DATABASE") or settings.METADATA_DATABASE


def _live_meta_endpoint() -> str:
    import os as _os
    return _os.environ.get("METADATA_ENDPOINT") or settings.METADATA_ENDPOINT


def _live_meta_db_type() -> str:
    import os as _os
    return _os.environ.get("METADATA_DB_TYPE") or settings.METADATA_DB_TYPE or "fabric_sql"


def _aad_dbs() -> set:
    """Databases (besides the metadata DB) reached on the SAME AAD-auth Postgres
    server — e.g. the data warehouse after the metadata/data split. Comma-listed
    in AAD_DATABASES. These share the metadata host + Entra token auth (no stored
    password) but are not the control plane."""
    import os as _os
    raw = _os.environ.get("AAD_DATABASES") or getattr(settings, "AAD_DATABASES", "") or ""
    return {x.strip().lower() for x in raw.split(",") if x.strip()}


def get_connection_pool(database: str, actor: Optional[str] = None,
                        role: str = "Viewer") -> ConnectionPool:
    """Get an internal pool or a currently registered source pool.

    Uses os.environ for metadata DB identity so live config updates take effect
    without requiring a full process restart.

    `actor` is the caller's identity, needed to read the source registry out of
    KaveonDB. It is optional only so the metadata-era paths above keep working;
    resolving a registered data source without it falls back to the legacy
    table, which no longer exists.
    """
    _is_meta = database == _live_meta_db()
    _is_aad_db = database.lower() in _aad_dbs()
    if _is_meta or _is_aad_db:
        with _pool_lock:
            if database in _pools:
                return _pools[database]
            db_type = _live_meta_db_type()
            pool_size = settings.MAX_POOL_SIZE_METADATA if _is_meta else settings.MAX_POOL_SIZE_DATAWAREHOUSE
            if db_type in ("fabric_sql", "azure_sql"):
                endpoint = _live_meta_endpoint()
                if not endpoint:
                    raise ValueError(f"No endpoint configured for metadata database: {database}")
                pool = ConnectionPool(endpoint, database, pool_size=pool_size, db_type=db_type)
            else:
                import os as _os
                pool = ConnectionPool(
                    "", database, pool_size=pool_size, db_type=db_type,
                    host=_os.environ.get("METADATA_HOST") or settings.METADATA_HOST,
                    port=int(_os.environ.get("METADATA_PORT") or settings.METADATA_PORT or
                             (5432 if db_type == "postgresql" else 3306)),
                )
            _pools[database] = pool
            return pool

    # Resolve on every external-source access. Reusing a pool before this
    # lookup let deactivated sources and changed credentials/endpoints survive
    # indefinitely in the process cache.
    ds = _resolve_data_source(database, actor, role)
    if ds is None:
        raise UnknownDataSource(database)

    ds_type = _map_ds_type(ds.get("type"))
    pool_size = settings.MAX_POOL_SIZE_DATAWAREHOUSE
    logical_db = str(ds.get("database_name") or database)
    conn_str = str(ds.get("connection_string") or "")
    if ds_type in ("postgresql", "mysql"):
        info = parse_db_url(conn_str) if conn_str else {
            "host": "", "port": None, "user": "", "password": "",
            "sslmode": "require", "database": "",
        }
        host = info["host"] or str(ds.get("host") or "")
        port = info["port"] or ds.get("port") or (5432 if ds_type == "postgresql" else 3306)
        user = info["user"] or str(ds.get("username") or "")
        password = info["password"] or str(ds.get("password") or "")
        sslmode = info["sslmode"] or str(ds.get("sslmode") or "require")
        if not host:
            raise ValueError(f"No host configured for {ds_type} data source: {database}")
        # The physical DB comes from the source's credential, not its routing
        # label. Keep pools keyed by the registered source identity below.
        physical_db = info.get("database") or ds.get("database") or logical_db
        pool_config = (ds_type, host, int(port), user, password, sslmode, str(physical_db))
        create_pool = lambda: ConnectionPool(
            "", str(physical_db), pool_size=pool_size, db_type=ds_type,
            host=host, port=int(port), user=user, password=password, sslmode=sslmode,
        )
    else:
        # External SQL must use the endpoint registered for this source. Never
        # route a missing/incomplete registration to a deployment-wide default.
        endpoint = conn_str
        if not endpoint:
            raise ValueError(f"No endpoint configured for database: {database}")
        pool_config = (ds_type, endpoint, logical_db)
        create_pool = lambda: ConnectionPool(endpoint, logical_db, pool_size=pool_size)

    import hashlib
    config_fingerprint = hashlib.sha256(repr(pool_config).encode("utf-8")).hexdigest()
    source_key = str(ds.get("id") or database)
    with _pool_lock:
        cached = _registered_pools.get(source_key)
        if cached and cached[0] == config_fingerprint:
            return cached[1]
        replacement = create_pool()
        # A changed source gets a new pool. Close idle connections from its old
        # pool; active requests retain their local pool reference and finish.
        if cached:
            old_pool = cached[1]
            with old_pool.lock:
                idle = [connection for connection in old_pool.all_connections if not connection.in_use]
                old_pool.all_connections = [connection for connection in old_pool.all_connections if connection.in_use]
                while not old_pool.available.empty():
                    try:
                        old_pool.available.get(block=False)
                    except Empty:
                        break
            for connection in idle:
                try:
                    connection.close()
                except Exception:
                    pass
        _registered_pools[source_key] = (config_fingerprint, replacement)
        pool = replacement
        return pool


def _kaveondb_source_row(database: str, actor: str, role: str) -> Optional[Dict[str, Any]]:
    """The registered data source named *database*, as a legacy-shaped row.

    Sources live in KaveonDB now; this reads them from there and returns the
    same keys the connection code below expects, with `connection_string`
    carrying the Key Vault envelope rather than a secret. Resolution of that
    envelope stays in `services.credentials.source_for_use`, which already
    knows how to read a Key Vault reference without a database connection.
    """
    from services import product_read_authority, source_secret_store

    documents = product_read_authority.list_documents("sources", actor, role)
    wanted = str(database)
    match = None
    for document in documents:
        if document.get("source_kind") != "data" or not document.get("is_active"):
            continue
        source_id = str(document.get("source_id") or "")
        if not source_id.startswith("data-"):
            continue
        # Callers pass either the routing label a dataset references or the
        # bare id, the same two ways the legacy lookup accepted.
        if str(document.get("database_name") or "") == wanted or source_id[5:] == wanted:
            match = document
            break
    if match is None:
        return None

    source_id = str(match.get("source_id"))[5:]
    reference = str(match.get("secret_ref") or "")
    if reference.startswith("https://"):
        envelope = reference
    elif reference.startswith("key-managed:"):
        # Written by the backfill, which recorded that a secret is managed
        # without naming it. The name is derived the way it was written.
        try:
            name = source_secret_store.secret_name("data", source_id)
            envelope = f"{source_secret_store.vault_url()}/secrets/{name}"
        except Exception:
            return None
    else:
        # No usable reference: fail closed rather than fall back to an
        # endpoint from the environment, which would connect somewhere the
        # source does not name.
        return None

    return {
        "id": source_id,
        "type": match.get("source_type"),
        "database_name": match.get("database_name"),
        "connection_string": KEY_VAULT_ENVELOPE + envelope,
    }


def _resolve_data_source(database: str, actor: Optional[str] = None,
                         role: str = "Viewer") -> Optional[Dict[str, Any]]:
    """Return {type, connection_string} for a registered data source, or None.

    KaveonDB first, because that is where sources are registered. The legacy
    path below reads the `data_sources` table out of the metadata database and
    cannot answer once that database is gone.
    """
    from services.credentials import source_for_use, CredentialError

    if actor:
        try:
            from services import product_read_authority
            if product_read_authority.enabled("sources"):
                row = _kaveondb_source_row(database, actor, role)
                # `source_for_use` takes its Key Vault branch for this
                # envelope and never touches the connection arguments, which
                # is why there is no connection to give it.
                return source_for_use(row, None, None) if row else None
        except CredentialError:
            raise
        except Exception as error:
            print(f"[Pool] Could not resolve data source {database} from KaveonDB: {type(error).__name__}")
            return None

    meta_db = _live_meta_db()
    if meta_db not in _pools:
        return None
    meta_pool = _pools[meta_db]
    is_pg_my = meta_pool.db_type in ("postgresql", "mysql")
    ph = "%s" if is_pg_my else "?"
    active = "TRUE" if is_pg_my else "1"
    conn = None
    try:
        conn = meta_pool.get_connection()
        # Try by database_name first, then by id (callers may pass either)
        result = conn.execute_query(
            f"SELECT id, type, connection_string, database_name "
            f"FROM data_sources "
            f"WHERE database_name = {ph} AND is_active = {active} ORDER BY id DESC",
            [database],
        )
        rows = result["rows_objects"]
        if rows:
            return source_for_use(rows[0], conn, ph)
        # Fallback: try matching by id (e.g. "31" passed as database)
        if database.isdigit():
            result = conn.execute_query(
                f"SELECT id, type, connection_string, database_name "
                f"FROM data_sources "
                f"WHERE id = {ph} AND is_active = {active} ORDER BY id DESC",
                [int(database)],
            )
            rows = result["rows_objects"]
            return source_for_use(rows[0], conn, ph) if rows else None
        return None
    except CredentialError:
        raise
    except Exception as e:
        print(f"[Pool] Could not resolve data source {database}: {e}")
        return None
    finally:
        if conn:
            meta_pool.return_connection(conn)


def _resolve_endpoint(database: str) -> str:
    """Query data_sources in the metadata DB to find the endpoint for *database*."""
    from services.credentials import source_for_use, CredentialError
    meta_db = _live_meta_db()
    if meta_db not in _pools:
        # Metadata pool not yet created — fall back to env var
        return settings.DATAWAREHOUSE_ENDPOINT or ""

    meta_pool = _pools[meta_db]
    conn = None
    try:
        conn = meta_pool.get_connection()
        result = conn.execute_query(
            "SELECT id, connection_string FROM data_sources "
            "WHERE database_name = ? AND is_active = 1 "
            "ORDER BY id DESC",
            [database],
        )
        if result["rows_objects"]:
            return source_for_use(result["rows_objects"][0], conn, "?")["connection_string"]
        return settings.DATAWAREHOUSE_ENDPOINT or ""
    except CredentialError:
        raise
    except Exception as e:
        print(f"[Pool] Could not resolve endpoint for {database}: {e}")
        return settings.DATAWAREHOUSE_ENDPOINT or ""
    finally:
        if conn:
            meta_pool.return_connection(conn)


def _collect_rows(cursor, columns: List[str], max_rows: Optional[int]):
    """Fetch at most `max_rows` rows (one more is read to learn whether the
    result was cut). Drivers that stream (pyodbc) stop reading here; the
    PostgreSQL/MySQL clients buffer the whole result on execute, which is why
    `_bound_rows` also wraps their statements in a LIMIT."""
    rows_arrays: List[list] = []
    rows_objects: List[dict] = []
    truncated = False
    want = None if not max_rows else int(max_rows) + 1
    batch = 1000
    while True:
        take = batch if want is None else min(batch, want - len(rows_arrays))
        if take <= 0:
            break
        chunk = cursor.fetchmany(take)
        if not chunk:
            break
        for row in chunk:
            safe_row = [_safe(v) for v in row]
            rows_arrays.append(safe_row)
            rows_objects.append({columns[i]: safe_row[i] for i in range(len(columns))})
        if len(chunk) < take:
            break
    if want is not None and len(rows_arrays) >= want:
        truncated = True
        del rows_arrays[max_rows:]
        del rows_objects[max_rows:]
    return rows_arrays, rows_objects, truncated


def _bound_rows(sql: str, db_type: str, max_rows: int) -> str:
    """Wrap a SELECT/WITH statement so the server returns at most max_rows+1
    rows. PostgreSQL and MySQL accept an ordered query as a derived table;
    T-SQL does not, and pyodbc streams anyway, so it is left to the fetch bound."""
    if db_type not in ("postgresql", "mysql"):
        return sql
    body = sql.strip().rstrip(";").rstrip()
    if not re.match(r"^(select|with)\b", body, re.I):
        return sql
    return f"SELECT * FROM ({body}) AS _bounded LIMIT {int(max_rows) + 1}"


def _bound_statement(sql: str, db_type: str, timeout_seconds: float) -> str:
    """Attach a per-statement execution bound in the dialect's own idiom.
    PostgreSQL: SET LOCAL inside the implicit transaction of one multi-statement
    message, so the pooled session's default is untouched. MySQL: the optimizer
    hint on the leading SELECT. SQL Server has no statement idiom; the driver
    timeout is set around the call instead (see execute_query)."""
    ms = max(1, int(round(timeout_seconds * 1000)))
    if db_type == "postgresql":
        return f"SET LOCAL statement_timeout = {ms}; {sql}"
    if db_type == "mysql":
        return re.sub(r"^(\s*select\b)", rf"\1 /*+ MAX_EXECUTION_TIME({ms}) */", sql, count=1, flags=re.I)
    return sql


def execute_query(sql: str, database: str, params: Optional[list] = None,
                  timeout_seconds: Optional[float] = None, max_rows: Optional[int] = None,
                  actor: Optional[str] = None, role: str = "Viewer") -> Dict[str, Any]:
    """
    Execute *sql* against *database* using the connection pool.
    Retries up to 3 attempts on stale-connection errors (08S01 / 10054), with a
    small backoff between attempts. Non-connection errors (e.g. SQL syntax) fail fast.
    `timeout_seconds` bounds the statement on the server (or the driver, for
    SQL Server); a bounded statement that runs over raises like any other error.
    """
    pool = get_connection_pool(database, actor, role)
    # Translate T-SQL idioms when the target is Postgres/MySQL (idempotent).
    sql = adapt_sql(sql, pool.db_type)
    if timeout_seconds:
        sql = _bound_statement(sql, pool.db_type, timeout_seconds)
    if max_rows:
        sql = _bound_rows(sql, pool.db_type, max_rows)
    driver_bound = bool(timeout_seconds) and pool.db_type in ("fabric_sql", "azure_sql")
    max_attempts = 3
    for attempt in range(max_attempts):
        conn = pool.get_connection()
        try:
            driver = getattr(conn, "connection", None) if driver_bound else None
            previous_timeout = getattr(driver, "timeout", None) if driver is not None else None
            if driver is not None:
                driver.timeout = int(math.ceil(timeout_seconds))
            try:
                result = conn.execute_query(sql, params, max_rows=max_rows)
            finally:
                if driver is not None:
                    driver.timeout = previous_timeout
            pool.return_connection(conn)
            return result
        except Exception as e:
            if attempt < max_attempts - 1 and is_connection_error(e):
                print(f"[Pool] Stale connection on {database} — discarding and retrying "
                      f"(attempt {attempt + 1}/{max_attempts})")
                pool.discard_connection(conn)
                time.sleep(0.15 * (attempt + 1))  # short linear backoff
                continue
            pool.return_connection(conn)
            raise
    raise Exception(f"Query failed after {max_attempts} attempts on {database}")


def execute_query_cancellable(
    sql: str, database: str, params: Optional[list] = None, cancel_event=None,
    max_rows: Optional[int] = None, actor: Optional[str] = None, role: str = "Viewer",
) -> Dict[str, Any]:
    """execute_query variant that supports mid-flight cancellation via cancel_event."""
    db_pool = get_connection_pool(database, actor, role)
    sql = adapt_sql(sql, db_pool.db_type)
    if max_rows:
        sql = _bound_rows(sql, db_pool.db_type, max_rows)
    conn = db_pool.get_connection(cancel_event=cancel_event)
    try:
        result = conn.execute_query_cancellable(sql, params, cancel_event=cancel_event, max_rows=max_rows)
        db_pool.return_connection(conn)
        return result
    except Exception as e:
        if is_connection_error(e):
            db_pool.discard_connection(conn)
        else:
            db_pool.return_connection(conn)
        raise


def get_tables(database: str, actor: Optional[str] = None,
               role: str = "Viewer") -> List[Dict[str, Any]]:
    pool = get_connection_pool(database, actor, role)
    conn = pool.get_connection()
    try:
        tables = conn.get_tables()
        return [
            {
                "id": f"{t['schema']}.{t['name']}",
                "schema": t["schema"],
                "name": t["name"],
                "fullName": f"{t['schema']}.{t['name']}",
            }
            for t in tables
        ]
    finally:
        pool.return_connection(conn)


def get_table_columns(table_id: str, database: str, actor: Optional[str] = None,
                      role: str = "Viewer") -> List[Dict[str, Any]]:
    parts = table_id.split(".")
    if len(parts) != 2:
        raise ValueError(f"Invalid table ID format: {table_id}")
    schema, table_name = parts
    pool = get_connection_pool(database, actor, role)
    conn = pool.get_connection()
    try:
        return conn.get_table_columns(schema, table_name)
    finally:
        pool.return_connection(conn)


def _write_probe_statements(db_type: str) -> List[str]:
    """
    Returns a pair of statements that verify write access then immediately roll back.
    Uses a temp table so nothing is left behind in the database.
    """
    if db_type in ("fabric_sql", "azure_sql"):
        return [
            "CREATE TABLE #_kaveon_probe (id INT)",
            "DROP TABLE #_kaveon_probe",
        ]
    if db_type == "postgresql":
        return [
            "CREATE TEMP TABLE _kaveon_probe (id INT) ON COMMIT DROP",
        ]
    # mysql — session-scoped temporary table, auto-dropped on disconnect
    return [
        "CREATE TEMPORARY TABLE _kaveon_probe (id INT)",
        "DROP TEMPORARY TABLE _kaveon_probe",
    ]


def probe_connection(
    endpoint: str, database: str, statements: Optional[List[str]] = None,
    db_type: str = "fabric_sql",
    host: str = "", port: int = 0,
) -> Dict[str, Any]:
    """
    Test an arbitrary connection (used by setup wizard).
    When called without explicit statements (plain connectivity test), also
    verifies write access via a temporary table that is immediately discarded.
    Returns {success, results} or {success, error_type, message}.
    """
    check_write = statements is None
    if statements is None:
        statements = ["SELECT 1 AS connection_test"] + _write_probe_statements(db_type)

    if db_type in ("fabric_sql", "azure_sql"):
        conn: Any = FabricSQLConnection(endpoint, database)
    elif db_type == "postgresql":
        conn = PostgreSQLConnection(host, port or 5432, database)
    elif db_type == "mysql":
        conn = MySQLConnection(host, port or 3306, database)
    else:
        return {"success": False, "error_type": "connection_failed", "message": f"Unsupported db_type: {db_type}"}
    try:
        conn.connect()
        results = []
        for stmt in statements:
            stmt = stmt.strip()
            if not stmt:
                continue
            result = conn.execute_query(stmt)
            results.append({
                "success": True,
                "row_count": result["row_count"],
                "rows": result["rows"][:10],
                "columns": result["columns"],
            })
        return {"success": True, "results": results}
    except Exception as e:
        raw = str(e).lower()
        if any(k in raw for k in ["login failed", "not authorized", "access denied", "permission denied",
                                   "token authentication failed", "privilege", "create"]):
            error_type = "access_denied"
        elif any(k in raw for k in ["cannot open database", "invalid database", "does not exist", "catalog not found"]):
            error_type = "db_not_found"
        elif any(k in raw for k in ["timeout", "timed out", "connection timeout"]):
            error_type = "timeout"
        else:
            error_type = "connection_failed"
        # Give a clearer message when write check fails
        if check_write and "create" in raw:
            return {"success": False, "error_type": "access_denied",
                    "message": "Connected successfully but write access was denied. Grant CREATE TABLE permission to the identity."}
        return {"success": False, "error_type": error_type, "message": str(e)}
    finally:
        try:
            conn.close()
        except Exception:
            pass
