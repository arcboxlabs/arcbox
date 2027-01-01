// events(), setLifecycle(), the capabilities handshake and create's run
// location against a mock daemon.
//
// setLifecycle's tri-state is the contract that matters: an omitted
// knob must be ABSENT on the wire (unchanged), null must be an explicit
// zero/UNSPECIFIED (restore the default), and a value must replace.
// Getting presence wrong silently rewrites deadlines the caller never
// touched.

import { create, toJson } from "@bufbuild/protobuf";
import { EmptySchema } from "@bufbuild/protobuf/wkt";
import type { Transport } from "@connectrpc/connect";
import { Code, ConnectError, createRouterTransport } from "@connectrpc/connect";
import { describe, expect, it } from "vitest";

import {
  ConnectionLostError,
  InvalidArgumentError,
  NotFoundError,
} from "../src/errors";
import type {
  CreateSandboxRequest,
  SetLifecycleRequest,
} from "../src/gen/arcbox/sandbox/v1/sandbox_pb";
import {
  CreateSandboxRequestSchema,
  CreateSandboxResponseSchema,
  GetCapabilitiesResponseSchema,
  IdleAction,
  KeepAliveSchema,
  NetworkMode,
  RunLocation,
  SandboxEventKind,
  SandboxEventSchema,
  SandboxService,
  WatchEventsResponseSchema,
} from "../src/gen/arcbox/sandbox/v1/sandbox_pb";
import { ArcBox, Sandbox } from "../src/sandbox";

function eventFrame(
  kind: SandboxEventKind,
  attributes: Record<string, string> = {},
) {
  return create(WatchEventsResponseSchema, {
    payload: {
      case: "event",
      value: create(SandboxEventSchema, {
        sandboxId: "sb-1",
        kind,
        attributes,
      }),
    },
  });
}

const keepAlive = create(WatchEventsResponseSchema, {
  payload: { case: "keepAlive", value: create(KeepAliveSchema) },
});

/** A Sandbox handle on a mock transport (no lifecycle routing involved). */
function sandboxOn(transport: Transport): Sandbox {
  return new Sandbox({ transport }, "sb-1");
}

describe("sandbox.events", () => {
  it("yields typed events and filters keepalives; a clean end ends the loop", async () => {
    const mock = createRouterTransport(({ service }) => {
      service(SandboxService, {
        // eslint-disable-next-line @typescript-eslint/require-await -- a server-streaming handler is an async generator
        async *events(req) {
          expect(req.sandboxId).toBe("sb-1");
          yield keepAlive;
          yield eventFrame(SandboxEventKind.CREATED);
          yield eventFrame(SandboxEventKind.READY);
          yield keepAlive;
          yield eventFrame(SandboxEventKind.PAUSING, {
            reason: "idle_timeout",
          });
          yield eventFrame(SandboxEventKind.PAUSED);
        },
      });
    });
    const sandbox = sandboxOn(mock);
    const seen: string[] = [];
    let reason = "";
    for await (const event of sandbox.events()) {
      seen.push(event.kind);
      if (event.kind === "pausing") {
        reason = event.attributes.reason ?? "";
      }
    }
    expect(seen).toEqual(["created", "ready", "pausing", "paused"]);
    expect(reason).toBe("idle_timeout");
  });

  it("a drop after frames flowed is the stream-death error", async () => {
    const mock = createRouterTransport(({ service }) => {
      service(SandboxService, {
        // eslint-disable-next-line @typescript-eslint/require-await -- a server-streaming handler is an async generator
        async *events() {
          yield eventFrame(SandboxEventKind.READY);
          throw new ConnectError("stream reset", Code.Unavailable);
        },
      });
    });
    const sandbox = sandboxOn(mock);
    const consume = async () => {
      for await (const event of sandbox.events()) {
        void event;
      }
    };
    await expect(consume()).rejects.toBeInstanceOf(ConnectionLostError);
  });

  it("a daemon-typed stream error keeps its own class", async () => {
    const mock = createRouterTransport(({ service }) => {
      service(SandboxService, {
        // eslint-disable-next-line @typescript-eslint/require-await -- a server-streaming handler is an async generator
        async *events() {
          yield eventFrame(SandboxEventKind.READY);
          throw new ConnectError("gone", Code.NotFound);
        },
      });
    });
    const sandbox = sandboxOn(mock);
    const consume = async () => {
      for await (const event of sandbox.events()) {
        void event;
      }
    };
    await expect(consume()).rejects.toBeInstanceOf(NotFoundError);
  });
});

function lifecycleProbe() {
  const requests: SetLifecycleRequest[] = [];
  const mock = createRouterTransport(({ service }) => {
    service(SandboxService, {
      setLifecycle(req) {
        requests.push(req);
        return create(EmptySchema);
      },
    });
  });
  return { sandbox: sandboxOn(mock), requests };
}

describe("sandbox.setLifecycle tri-state", () => {
  it("an empty update sends every knob absent (all unchanged)", async () => {
    const { sandbox, requests } = lifecycleProbe();
    await sandbox.setLifecycle({});
    expect(requests[0]?.ttlSeconds).toBeUndefined();
    expect(requests[0]?.idleTimeoutSeconds).toBeUndefined();
    expect(requests[0]?.onIdle).toBeUndefined();
  });

  it("values replace: ttl re-arms from now, idle window swaps", async () => {
    const { sandbox, requests } = lifecycleProbe();
    await sandbox.setLifecycle({ ttlMs: 5000, idleTimeoutMs: 30000 });
    expect(requests[0]?.ttlSeconds).toBe(5);
    expect(requests[0]?.idleTimeoutSeconds).toBe(30);
    expect(requests[0]?.onIdle).toBeUndefined();
  });

  it("null restores the default: explicit zero / UNSPECIFIED on the wire", async () => {
    const { sandbox, requests } = lifecycleProbe();
    await sandbox.setLifecycle({ ttlMs: null, onIdle: null });
    expect(requests[0]?.ttlSeconds).toBe(0);
    expect(requests[0]?.idleTimeoutSeconds).toBeUndefined();
    expect(requests[0]?.onIdle).toBe(IdleAction.UNSPECIFIED);
  });

  it("onIdle maps the policy names", async () => {
    const { sandbox, requests } = lifecycleProbe();
    await sandbox.setLifecycle({ onIdle: "pause" });
    expect(requests[0]?.onIdle).toBe(IdleAction.PAUSE);
    await sandbox.setLifecycle({ onIdle: "kill" });
    expect(requests[1]?.onIdle).toBe(IdleAction.KILL);
  });
});

function capsTransport(counter: { calls: number }, failFirst = false) {
  return createRouterTransport(({ service }) => {
    service(SandboxService, {
      getCapabilities() {
        counter.calls += 1;
        if (failFirst && counter.calls === 1) {
          throw new ConnectError("starting up", Code.Unavailable);
        }
        return create(GetCapabilitiesResponseSchema, {
          daemonVersion: "0.9.0",
          protocol: 1,
          features: ["pause_resume", "auto_resume"],
          nestedVirt: { supported: false, reason: "requires M3 or newer" },
          locations: [
            {
              location: RunLocation.HOST,
              backend: "vz",
              available: true,
              pauseResume: true,
              pauseAvailable: counter.calls === 1,
              pauseUnavailableReason:
                counter.calls === 1 ? "" : "the console session is locked",
              portPublishing: true,
            },
            {
              location: RunLocation.NESTED,
              unavailableReason: "requires M3 or newer",
              pauseResume: true,
              pauseUnavailableReason: "requires M3 or newer",
              portPublishing: true,
            },
            // A location from a newer daemon is not offered.
            { location: 7 as RunLocation, available: true },
          ],
        });
      },
    });
  });
}

describe("arcbox.capabilities", () => {
  it("maps the handshake and caches it per client", async () => {
    const counter = { calls: 0 };
    const box = new ArcBox({ transport: capsTransport(counter) });
    const caps = await box.capabilities();
    expect(caps).toEqual({
      daemonVersion: "0.9.0",
      protocol: 1,
      features: ["pause_resume", "auto_resume"],
      nestedVirt: { supported: false, reason: "requires M3 or newer" },
      locations: [
        {
          location: "host",
          backend: "vz",
          available: true,
          pauseResume: true,
          pauseAvailable: true,
          warmPrespawn: false,
          portPublishing: true,
          bindMounts: false,
        },
        {
          location: "nested",
          available: false,
          unavailableReason: "requires M3 or newer",
          pauseResume: true,
          pauseAvailable: false,
          pauseUnavailableReason: "requires M3 or newer",
          warmPrespawn: false,
          portPublishing: true,
          bindMounts: false,
        },
      ],
    });
    await box.capabilities();
    expect(counter.calls).toBe(1);
  });

  it("refresh asks again, so a pause that became unavailable shows", async () => {
    const counter = { calls: 0 };
    const box = new ArcBox({ transport: capsTransport(counter) });
    expect((await box.capabilities()).locations[0]?.pauseAvailable).toBe(true);
    const host = (await box.capabilities({ refresh: true })).locations[0];
    expect(host?.pauseAvailable).toBe(false);
    expect(host?.pauseUnavailableReason).toBe("the console session is locked");
    expect(counter.calls).toBe(2);
  });

  it("does not cache a failed fetch", async () => {
    const counter = { calls: 0 };
    const box = new ArcBox({ transport: capsTransport(counter, true) });
    await expect(box.capabilities()).rejects.toThrow("starting up");
    const caps = await box.capabilities();
    expect(caps.protocol).toBe(1);
    expect(counter.calls).toBe(2);
  });
});

function createProbe() {
  const requests: CreateSandboxRequest[] = [];
  const transport = createRouterTransport(({ service }) => {
    service(SandboxService, {
      create(request) {
        requests.push(request);
        return create(CreateSandboxResponseSchema, { id: request.id });
      },
    });
  });
  return { box: new ArcBox({ transport }), requests };
}

describe("arcbox.create runLocation", () => {
  it("leaves the location to the daemon when unset", async () => {
    const { box, requests } = createProbe();
    await box.create("", { waitUntilReady: false });
    expect(requests[0]?.runLocation).toBe(RunLocation.UNSPECIFIED);
  });

  it("maps each location onto the wire", async () => {
    const { box, requests } = createProbe();
    await box.create("", { waitUntilReady: false, runLocation: "nested" });
    await box.create("", { waitUntilReady: false, runLocation: "host" });
    expect(requests.map((r) => r.runLocation)).toEqual([
      RunLocation.NESTED,
      RunLocation.HOST,
    ]);
  });
});

describe("arcbox.create network and egress policy", () => {
  it("leaves network absent when no network or egress option is set", async () => {
    const { box, requests } = createProbe();
    await box.create("", { waitUntilReady: false });
    expect(requests[0]?.network).toBeUndefined();
  });

  it("serializes flat and NetworkSpec egress options to wire and proto JSON", async () => {
    const { box, requests } = createProbe();
    await box.create("", {
      waitUntilReady: false,
      allowHostPorts: [8080, 5432],
      allowHost: true,
      allowLocalNetwork: true,
    });
    await box.create("", {
      waitUntilReady: false,
      network: {
        enabled: true,
        allowHostPorts: [3000],
        allowLocalNetwork: true,
      },
    });
    await box.create("", { waitUntilReady: false, network: false });

    expect(requests[0]?.network).toMatchObject({
      mode: NetworkMode.ENABLED,
      allowHostPorts: [8080, 5432],
      allowHost: true,
      allowLocalNetwork: true,
    });
    const json = toJson(CreateSandboxRequestSchema, requests[0]!, {
      useProtoFieldName: true,
    }) as Record<string, unknown>;
    expect(json.network).toEqual({
      mode: "NETWORK_MODE_ENABLED",
      allow_host_ports: [8080, 5432],
      allow_host: true,
      allow_local_network: true,
    });

    expect(requests[1]?.network).toMatchObject({
      mode: NetworkMode.ENABLED,
      allowHostPorts: [3000],
      allowHost: false,
      allowLocalNetwork: true,
    });
    expect(requests[2]?.network?.mode).toBe(NetworkMode.NONE);
  });

  it("rejects conflicting disabled network and out-of-range ports", async () => {
    const { box } = createProbe();
    await expect(
      box.create("", {
        waitUntilReady: false,
        network: false,
        allowHost: true,
      }),
    ).rejects.toBeInstanceOf(InvalidArgumentError);
    await expect(
      box.create("", {
        waitUntilReady: false,
        allowHostPorts: [0],
      }),
    ).rejects.toBeInstanceOf(InvalidArgumentError);
    await expect(
      box.create("", {
        waitUntilReady: false,
        allowHostPorts: [70000],
      }),
    ).rejects.toBeInstanceOf(InvalidArgumentError);
  });
});
