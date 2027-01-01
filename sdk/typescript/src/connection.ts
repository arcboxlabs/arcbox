import { homedir } from "node:os";
import { join } from "node:path";

import type { Transport } from "@connectrpc/connect";

import { InvalidArgumentError } from "./errors";

/**
 * Connection configuration for reaching an ArcBox daemon.
 *
 * Resolution order for every field: explicit option > environment > default.
 * The default transport uses the local daemon's Unix socket. An explicit API
 * URL (option or `ARCBOX_API_URL`) connects through your own remote proxy.
 */
export interface ConnectionOptions {
  /** Unix socket path of the local daemon (env: `ARCBOX_SOCKET`). */
  socketPath?: string;
  /** Base URL of your remote daemon proxy (env: `ARCBOX_API_URL`). */
  apiUrl?: string;
  /**
   * Bearer credential attached as an `Authorization` header when set
   * (env: `ARCBOX_API_KEY`). Unused by the local daemon, which trusts
   * socket file permissions instead.
   */
  apiKey?: string;
  /** Per-RPC deadline in milliseconds for unary calls. Streams are exempt. */
  requestTimeoutMs?: number;
  /** Extra HTTP headers attached to every RPC request. */
  headers?: Record<string, string>;
  /** Debug mode flag propagated from higher-level shims (such as E2B). */
  debug?: boolean;
  /**
   * Injected connect-es Transport, replacing socket/URL resolution
   * entirely — the mock/testing seam.
   */
  transport?: Transport;
}

/** A fully resolved connection target. */
export interface ResolvedConnection {
  /**
   * Base URL handed to the transport. For a Unix socket this is a
   * placeholder (`http://arcbox`) that only supplies the Host header and
   * request paths — the connection itself goes to `socketPath`.
   */
  baseUrl: string;
  /** Unix socket to dial; unset when a daemon proxy URL is configured. */
  socketPath?: string;
  /** Bearer credential to attach, when set. */
  apiKey?: string;
  /** Per-unary-RPC deadline in milliseconds, when set. */
  requestTimeoutMs?: number;
  /** Extra HTTP headers attached to every RPC request, when set. */
  headers?: Record<string, string>;
  /** Debug mode flag, when set. */
  debug?: boolean;
}

/**
 * Placeholder authority for Unix-socket requests. Node's `http.request`
 * takes the connection target from `socketPath` and uses the URL only for
 * the Host header and path, so any stable name works here.
 */
export const UDS_BASE_URL = "http://arcbox";

/** Default socket location relative to the daemon data dir: `run/arcbox.sock`. */
function defaultSocketPath(env: NodeJS.ProcessEnv): string {
  // Mirrors arcbox-constants paths.rs (HostLayout::resolve_for_profile_from_env):
  // `<data_dir>/run/arcbox.sock`, data dir from a non-empty ARCBOX_DATA_DIR,
  // else the ARCBOX_PROFILE default — `~/.arcbox`, or `~/.arcbox-dev` for the
  // development profile.
  const dataDir =
    env.ARCBOX_DATA_DIR !== undefined && env.ARCBOX_DATA_DIR !== ""
      ? env.ARCBOX_DATA_DIR
      : join(homedir(), profileDataDirName(env.ARCBOX_PROFILE));
  return join(dataDir, "run", "arcbox.sock");
}

/**
 * `ARCBOX_PROFILE` → default data dir name. Parsing mirrors the daemon's
 * `ArcboxProfile::from_str` (trimmed, case-insensitive, `development`/`dev`)
 * with unknown values falling back to production, exactly like
 * `from_env_or_default`.
 */
function profileDataDirName(profile: string | undefined): string {
  const parsed = profile?.trim().toLowerCase();
  return parsed === "development" || parsed === "dev"
    ? ".arcbox-dev"
    : ".arcbox";
}

/**
 * Resolve connection options against the environment.
 *
 * Transport selection: an explicit `socketPath` and an explicit `apiUrl` are
 * contradictory and rejected. At the environment level `ARCBOX_API_URL`
 * wins over `ARCBOX_SOCKET` and selects the configured daemon proxy URL.
 */
export function resolveConnection(
  options: ConnectionOptions = {},
  env: NodeJS.ProcessEnv = process.env,
): ResolvedConnection {
  if (options.socketPath !== undefined && options.apiUrl !== undefined) {
    throw new InvalidArgumentError(
      "connection.socketPath and connection.apiUrl are mutually exclusive: " +
        "a connection dials either the local Unix socket or a remote URL",
    );
  }

  const apiKey = options.apiKey ?? env.ARCBOX_API_KEY;
  const requestTimeoutMs = options.requestTimeoutMs;
  const common = {
    ...(apiKey !== undefined && { apiKey }),
    ...(requestTimeoutMs !== undefined && { requestTimeoutMs }),
    ...(options.headers !== undefined && { headers: options.headers }),
    ...(options.debug !== undefined && { debug: options.debug }),
  };

  if (options.socketPath !== undefined) {
    return { baseUrl: UDS_BASE_URL, socketPath: options.socketPath, ...common };
  }
  if (options.apiUrl !== undefined) {
    return { baseUrl: options.apiUrl, ...common };
  }
  if (env.ARCBOX_API_URL !== undefined && env.ARCBOX_API_URL !== "") {
    return { baseUrl: env.ARCBOX_API_URL, ...common };
  }
  const socketPath =
    env.ARCBOX_SOCKET !== undefined && env.ARCBOX_SOCKET !== ""
      ? env.ARCBOX_SOCKET
      : defaultSocketPath(env);
  return { baseUrl: UDS_BASE_URL, socketPath, ...common };
}
