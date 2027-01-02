import type { Interceptor, Transport } from "@connectrpc/connect";
import { createConnectTransport } from "@connectrpc/connect-node";
import { isObjectEmpty } from "foxts/is-object-empty";

import type { ConnectionOptions, ResolvedConnection } from "./connection";
import { resolveConnection } from "./connection";

/**
 * A resolved transport plus the per-unary deadline call sites apply.
 *
 * `requestTimeoutMs` is deliberately NOT wired as the transport's
 * `defaultTimeoutMs`: that default applies to every call including
 * long-lived server streams (Events, AttachExecution), which must stay
 * open indefinitely. Unary call sites pass it as `timeoutMs` instead.
 */
export interface ClientContext {
  readonly transport: Transport;
  readonly requestTimeoutMs?: number;
  readonly debug?: boolean;
}

/**
 * Build the connect-es transport for a connection.
 *
 * For Unix sockets, `@connectrpc/connect-node`'s
 * HTTP/1.1 transport forwards `nodeOptions` verbatim into Node's
 * `http.request(url, options)` — see connect-node `node-transport-options.d.ts`
 * (`NodeHttp1TransportOptions.nodeOptions: Omit<http.RequestOptions, "signal">`,
 * "Options passed to the request() call of the Node.js built-in http or
 * https module") and `node-universal-client.js` (`createNodeHttp1Client`
 * → `h1Request`: `http.request(url, { ...nodeOptions, headers, method })`).
 * Node core's `http.RequestOptions.socketPath` then dials the Unix domain
 * socket, while the URL contributes only the request path and Host header
 * — hence the placeholder `baseUrl` (`UDS_BASE_URL`). No undici Agent is
 * needed: the hook is first-class and typed.
 *
 * HTTP/1.1 covers every RPC shape the sandbox surface uses: unary,
 * server-streaming (Events, AttachExecution, ReadFile, WatchDir), and
 * client-streaming (WriteFile, StreamStdin — Node's http client streams
 * request bodies, unlike fetch over h1). Only bidi streaming would
 * require HTTP/2, and the surface has none.
 */
export function createClientContext(
  options: ConnectionOptions = {},
): ClientContext {
  if (options.transport !== undefined) {
    const defaults = buildDefaultHeaders(options.headers, options.apiKey);
    const transport =
      defaults === undefined
        ? options.transport
        : withDefaultHeaders(options.transport, defaults);
    return {
      transport,
      ...(options.requestTimeoutMs !== undefined && {
        requestTimeoutMs: options.requestTimeoutMs,
      }),
      ...(options.debug !== undefined && { debug: options.debug }),
    };
  }
  const conn = resolveConnection(options);
  return {
    transport: createUdsOrTcpTransport(conn),
    ...(conn.requestTimeoutMs !== undefined && {
      requestTimeoutMs: conn.requestTimeoutMs,
    }),
    ...(conn.debug !== undefined && { debug: conn.debug }),
  };
}

function createUdsOrTcpTransport(conn: ResolvedConnection): Transport {
  const interceptors: Interceptor[] = [];
  const defaults = buildDefaultHeaders(conn.headers, conn.apiKey);
  if (defaults !== undefined) {
    interceptors.push(headerInjector(defaults));
  }
  return createConnectTransport({
    httpVersion: "1.1",
    baseUrl: conn.baseUrl,
    interceptors,
    ...(!(conn.socketPath === undefined) && {
      nodeOptions: { socketPath: conn.socketPath },
    }),
  });
}

/**
 * Call options for a plain unary RPC: the per-request deadline, when one
 * is configured. Streams and long-polls never receive it.
 */
export function unaryOptions(ctx: ClientContext): { timeoutMs?: number } {
  return ctx.requestTimeoutMs === undefined
    ? {}
    : { timeoutMs: ctx.requestTimeoutMs };
}

function buildDefaultHeaders(
  headers: Record<string, string> | undefined,
  apiKey: string | undefined,
): Record<string, string> | undefined {
  const out: Record<string, string> = {};
  if (headers !== undefined) {
    const entries = Object.entries(headers);
    for (let i = 0, len = entries.length; i < len; i++) {
      const entry = entries[i]!;
      out[entry[0]] = entry[1];
    }
  }
  if (apiKey !== undefined && apiKey !== "") {
    const keys = Object.keys(out);
    let hasAuth = false;
    for (let i = 0, len = keys.length; i < len; i++) {
      if (keys[i]!.toLowerCase() === "authorization") {
        hasAuth = true;
        break;
      }
    }
    if (!hasAuth) {
      out.Authorization = `Bearer ${apiKey}`;
    }
  }
  return isObjectEmpty(out) ? undefined : out;
}

function headerInjector(
  defaults: Readonly<Record<string, string>>,
): Interceptor {
  const entries = Object.entries(defaults);
  return (next) => (req) => {
    for (let i = 0, len = entries.length; i < len; i++) {
      const entry = entries[i]!;
      if (!req.header.has(entry[0])) {
        req.header.set(entry[0], entry[1]);
      }
    }
    return next(req);
  };
}

function mergeHeaders(
  defaults: Readonly<Record<string, string>>,
  callHeaders: Parameters<Transport["unary"]>[3],
): Headers {
  const merged = new Headers(defaults);
  if (callHeaders !== undefined) {
    const override = new Headers(callHeaders);
    override.forEach((value, key) => {
      merged.set(key, value);
    });
  }
  return merged;
}

function withDefaultHeaders(
  base: Transport,
  defaults: Readonly<Record<string, string>>,
): Transport {
  return {
    unary(method, signal, timeoutMs, header, input, contextValues) {
      return base.unary(
        method,
        signal,
        timeoutMs,
        mergeHeaders(defaults, header),
        input,
        contextValues,
      );
    },
    stream(method, signal, timeoutMs, header, input, contextValues) {
      return base.stream(
        method,
        signal,
        timeoutMs,
        mergeHeaders(defaults, header),
        input,
        contextValues,
      );
    },
  };
}
