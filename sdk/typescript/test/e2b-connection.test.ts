import { create } from "@bufbuild/protobuf";
import { EmptySchema } from "@bufbuild/protobuf/wkt";
import type { HandlerContext, Transport } from "@connectrpc/connect";
import { createRouterTransport } from "@connectrpc/connect";
import { describe, expect, it } from "vitest";

import { resolveConnection } from "../src/connection";
import { Sandbox } from "../src/e2b/index";
import { resolveE2BConnection } from "../src/e2b/sandbox";
import {
  SandboxInfoSchema,
  SandboxService,
  SandboxState as SandboxStateProto,
} from "../src/gen/arcbox/sandbox/v1/sandbox_pb";

interface Call {
  method: string;
  auth: string | null;
  trace: string | null;
  timeoutMs: number | undefined;
}

function createRecordingDaemon(): { calls: Call[]; transport: Transport } {
  const calls: Call[] = [];
  const rec = <T>(method: string, ctx: HandlerContext, out: T): T => {
    calls.push({
      method,
      auth: ctx.requestHeader.get("authorization"),
      trace: ctx.requestHeader.get("x-custom-trace"),
      timeoutMs: ctx.timeoutMs(),
    });
    return out;
  };
  const info = create(SandboxInfoSchema, {
    id: "sb-1",
    state: SandboxStateProto.READY,
    template: "base",
  });
  const transport = createRouterTransport(({ service }) => {
    service(SandboxService, {
      create(_r, c) {
        return rec("create", c, {});
      },
      inspect(_r, c) {
        return rec("inspect", c, info);
      },
      setLifecycle(_r, c) {
        return rec("setLifecycle", c, create(EmptySchema));
      },
      pause(_r, c) {
        return rec("pause", c, create(EmptySchema));
      },
      remove(_r, c) {
        return rec("remove", c, create(EmptySchema));
      },
      list(_r, c) {
        return rec("list", c, { sandboxes: [], nextPageToken: "" });
      },
    });
  });
  return { calls, transport };
}

describe("e2b Sandbox connection options propagation", () => {
  it("propagates apiKey, headers, and requestTimeoutMs across static and instance calls", async () => {
    const daemon = createRecordingDaemon();
    const base = {
      apiKey: "secret-key",
      requestTimeoutMs: 4000,
      headers: { "x-custom-trace": "trace-1" },
      connection: { transport: daemon.transport },
    };

    const sandbox = await Sandbox.create("base", base);
    await sandbox.isRunning();
    await sandbox.getInfo({
      apiKey: "override-key",
      requestTimeoutMs: 1500,
      headers: { "x-custom-trace": "trace-2" },
    });
    await sandbox.pause();
    await sandbox.connect({
      timeoutMs: 90000,
      headers: { "x-custom-trace": "trace-connect" },
    });
    await Sandbox.list(base);
    await Sandbox.setTimeout("sb-1", 60000, base);
    await Sandbox.kill("sb-1", base);

    const created = daemon.calls.find((c) => c.method === "create");
    expect(created).toMatchObject({
      auth: "Bearer secret-key",
      trace: "trace-1",
    });
    expect(created?.timeoutMs).toBeLessThanOrEqual(4000);

    const overridden = daemon.calls.find((c) => c.trace === "trace-2");
    expect(overridden?.auth).toBe("Bearer override-key");
    expect(overridden?.timeoutMs).toBeLessThanOrEqual(1500);

    const connected = daemon.calls.find((c) => c.trace === "trace-connect");
    expect(connected?.auth).toBe("Bearer secret-key");

    const statics = ["list", "setLifecycle", "remove"];
    for (let i = 0, len = statics.length; i < len; i++) {
      const call = daemon.calls.findLast((c) => c.method === statics[i]);
      expect(call).toMatchObject({
        auth: "Bearer secret-key",
        trace: "trace-1",
      });
    }
  });

  it("derives apiUrl from domain and debug when apiUrl is not explicitly given", () => {
    expect(
      resolveConnection(
        resolveE2BConnection({
          domain: "sandbox.example.com",
          apiKey: "k1",
          requestTimeoutMs: 2500,
        }),
        {},
      ),
    ).toMatchObject({
      baseUrl: "https://sandbox.example.com",
      apiKey: "k1",
      requestTimeoutMs: 2500,
    });

    expect(
      resolveConnection(
        resolveE2BConnection({
          domain: "localhost:8080",
          debug: true,
          accessToken: "tok-2",
        }),
        {},
      ),
    ).toMatchObject({
      baseUrl: "http://localhost:8080",
      apiKey: "tok-2",
      debug: true,
    });

    expect(
      resolveConnection(
        resolveE2BConnection({
          domain: "ignored.example.com",
          apiUrl: "http://127.0.0.1:7777",
        }),
        {},
      ).baseUrl,
    ).toBe("http://127.0.0.1:7777");
  });
});
