import { create } from "@bufbuild/protobuf";
import { EmptySchema } from "@bufbuild/protobuf/wkt";
import type { Transport } from "@connectrpc/connect";
import { createRouterTransport } from "@connectrpc/connect";
import { describe, expect, it } from "vitest";

import { InvalidArgumentError, Sandbox } from "../src/e2b/index";
import type { StartExecutionRequest } from "../src/gen/arcbox/sandbox/v1/process_pb";
import {
  ExecutionEventSchema,
  ExecutionSchema,
  ExecutionState,
  SandboxProcessService,
} from "../src/gen/arcbox/sandbox/v1/process_pb";
import {
  SandboxInfoSchema,
  SandboxService,
  SandboxState as SandboxStateProto,
} from "../src/gen/arcbox/sandbox/v1/sandbox_pb";

class GitMockDaemon {
  readonly execRequests: StartExecutionRequest[] = [];
  readonly transport: Transport;

  constructor() {
    this.transport = createRouterTransport(({ service }) => {
      service(SandboxService, {
        inspect() {
          return create(SandboxInfoSchema, {
            id: "sb-1",
            state: SandboxStateProto.READY,
            template: "base",
          });
        },
        setLifecycle() {
          return create(EmptySchema);
        },
      });
      service(SandboxProcessService, {
        startExecution: (req) => {
          this.execRequests.push(req);
          return create(ExecutionSchema, { id: "cmd" });
        },
        waitExecution: () =>
          create(ExecutionSchema, {
            id: "cmd",
            state: ExecutionState.EXITED,
            exitStatus: { status: { case: "code", value: 0 } },
          }),
        // eslint-disable-next-line @typescript-eslint/require-await -- server-streaming mock
        async *attachExecution() {
          yield create(ExecutionEventSchema, {
            event: {
              case: "exited",
              value: {
                execution: create(ExecutionSchema, {
                  id: "cmd",
                  state: ExecutionState.EXITED,
                  exitStatus: { status: { case: "code", value: 0 } },
                }),
              },
            },
          });
        },
      });
    });
  }
}

describe("e2b git argument hardening", () => {
  it("rejects leading '-' arguments before running any command", async () => {
    const daemon = new GitMockDaemon();
    const sandbox = await Sandbox.connect("sb-1", {
      connection: { transport: daemon.transport },
    });

    const badCalls = [
      () =>
        sandbox.git.clone("--upload-pack=touch /tmp/pwn", "/workspace/repo"),
      () => sandbox.git.clone("https://example.com/r.git", "-bad-path"),
      () =>
        sandbox.git.clone("https://example.com/r.git", "/workspace/repo", {
          branch: "--upload-pack=evil",
        }),
      () => sandbox.git.init("-bad"),
      () =>
        sandbox.git.remoteAdd(
          "/workspace/repo",
          "-origin",
          "https://example.com/r.git",
        ),
      () =>
        sandbox.git.remoteAdd(
          "/workspace/repo",
          "origin",
          "--upload-pack=evil",
        ),
      () => sandbox.git.remoteGet("/workspace/repo", "--all"),
      () => sandbox.git.status(" -bad"),
      () => sandbox.git.createBranch("/workspace/repo", "--force"),
      () => sandbox.git.checkoutBranch("/workspace/repo", "--orphan"),
      () => sandbox.git.deleteBranch("/workspace/repo", "-m"),
      () => sandbox.git.add("/workspace/repo", ["--force"]),
      () => sandbox.git.push("/workspace/repo", "--mirror"),
      () => sandbox.git.push("/workspace/repo", "origin", "--delete"),
      () => sandbox.git.pull("/workspace/repo", "--upload-pack=evil"),
      () => sandbox.git.setConfig("/workspace/repo", "--file=/etc/passwd", "x"),
      () => sandbox.git.getConfig("/workspace/repo", "--list"),
    ];

    for (let i = 0, len = badCalls.length; i < len; i++) {
      const call = badCalls[i]!;
      // eslint-disable-next-line no-await-in-loop -- sequential assertions
      await expect(call()).rejects.toBeInstanceOf(InvalidArgumentError);
    }
    expect(daemon.execRequests).toHaveLength(0);
  });

  it("places '--' separators and quotes positional arguments across git verbs", async () => {
    const daemon = new GitMockDaemon();
    const sandbox = await Sandbox.connect("sb-1", {
      connection: { transport: daemon.transport },
    });

    await sandbox.git.clone("https://example.com/a b.git", "/tmp/my repo", {
      branch: "main",
      depth: 1,
    });
    await sandbox.git.init("/tmp/my repo");
    await sandbox.git.remoteAdd(
      "/tmp/my repo",
      "origin",
      "https://example.com/a'b.git",
    );
    await sandbox.git.remoteGet("/tmp/my repo", "origin");
    await sandbox.git.status("/tmp/my repo");
    await sandbox.git.createBranch("/tmp/my repo", "feat/x");
    await sandbox.git.checkoutBranch("/tmp/my repo", "feat/x");
    await sandbox.git.deleteBranch("/tmp/my repo", "feat/x");
    await sandbox.git.add("/tmp/my repo", ["file one.txt"]);
    await sandbox.git.push("/tmp/my repo", "origin", "main");
    await sandbox.git.pull("/tmp/my repo", "origin", "main");

    const commands = daemon.execRequests.map((req) => req.cmd.at(-1) ?? "");
    expect(commands).toEqual([
      "git 'clone' '--branch' 'main' '--depth' '1' '--' 'https://example.com/a b.git' '/tmp/my repo'",
      "git init -- '/tmp/my repo'",
      String.raw`git -C '/tmp/my repo' 'remote' 'add' '--' 'origin' 'https://example.com/a'\''b.git'`,
      "git -C '/tmp/my repo' 'remote' 'get-url' '--' 'origin'",
      "git -C '/tmp/my repo' 'status' '--porcelain=v1' '--'",
      "git -C '/tmp/my repo' 'branch' '--' 'feat/x'",
      "git -C '/tmp/my repo' 'checkout' '--end-of-options' 'feat/x' '--'",
      "git -C '/tmp/my repo' 'branch' '-D' '--' 'feat/x'",
      "git -C '/tmp/my repo' 'add' '--' 'file one.txt'",
      "git -C '/tmp/my repo' 'push' '--' 'origin' 'main'",
      "git -C '/tmp/my repo' 'pull' '--' 'origin' 'main'",
    ]);
  });
});
