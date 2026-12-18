import { describe, expect, test } from "bun:test";

import { operations } from "../src/operations/index.js";
import { changeMailboxes, parseRecipient, reply, setKeywords } from "../src/operations/commands.js";
import { listMessages, listPendingWork, searchMessages } from "../src/operations/read.js";
import { fakeConnection, fakeFetch } from "./helpers.js";

describe("registry", () => {
  test("tool names are unique snake_case; CLI paths are unique", () => {
    const names = operations.map((op) => op.mcpName);
    expect(new Set(names).size).toBe(names.length);
    for (const name of names) expect(name).toMatch(/^[a-z][a-z0-9_]*$/);
    const paths = operations.map((op) => op.cli.path.join(" "));
    expect(new Set(paths).size).toBe(paths.length);
  });

  test("write operations are described as WRITE and carry the retry id field", () => {
    for (const op of operations.filter((op) => op.mutates)) {
      expect(op.description.startsWith("WRITE:")).toBe(true);
      expect(Object.keys(op.argSchema)).toContain("id");
    }
    // The ported tool set survives, including the kernel pending-work read.
    const names = operations.map((op) => op.mcpName);
    for (const expected of [
      "list_accounts",
      "search_messages",
      "get_message",
      "get_thread",
      "list_pending_work",
      "create_mailbox",
      "delete_mailbox",
      "set_keywords",
      "change_mailboxes",
      "send_message",
      "reply",
      "trigger_sync",
    ]) {
      expect(names).toContain(expected);
    }
  });
});

describe("read handlers", () => {
  test("search renders as a windowed mailList query with freeText", async () => {
    const { fetch, requests } = fakeFetch([
      { status: 200, json: { generation: 1, data: { rows: [], nextCursor: null } } },
    ]);
    await searchMessages.handler(fakeConnection(fetch), {
      query: "from:alice is:unread",
      limit: 25,
      cursor: "abc",
    });
    expect(requests[0]?.body).toEqual({
      mailList: {
        accountId: null,
        mailboxId: null,
        freeText: "from:alice is:unread",
        isRead: null,
        isFlagged: null,
        hasAttachment: null,
        limit: 25,
        cursor: "abc",
      },
    });
  });

  test("list passes windowing and filters through", async () => {
    const { fetch, requests } = fakeFetch([
      { status: 200, json: { generation: 1, data: { rows: [], nextCursor: "next" } } },
    ]);
    const result = (await listMessages.handler(fakeConnection(fetch), {
      accountId: "a1",
      mailboxId: "mb1",
      isRead: false,
      limit: 10,
    })) as { data: { nextCursor: string | null } };
    const body = requests[0]?.body as { mailList: Record<string, unknown> };
    expect(body.mailList.accountId).toBe("a1");
    expect(body.mailList.isRead).toBe(false);
    expect(body.mailList.limit).toBe(10);
    expect(result.data.nextCursor).toBe("next");
  });
  test("list_pending_work queries the pendingWork family", async () => {
    const { fetch, requests } = fakeFetch([
      {
        status: 200,
        json: {
          generation: 3,
          data: { authored: [], patches: [], mailboxRequests: [], notices: [] },
        },
      },
    ]);
    const result = (await listPendingWork.handler(fakeConnection(fetch), {
      accountId: "a1",
    })) as { data: { authored: unknown[]; patches: unknown[]; notices: unknown[] } };
    expect(requests[0]?.body).toEqual({ pendingWork: { accountId: "a1" } });
    expect(result.data.authored).toEqual([]);
  });
});

describe("write handlers", () => {
  test("change_mailboxes posts a net delta and rejects empty changes", async () => {
    const { fetch, requests } = fakeFetch([{ status: 200, json: { generation: 11 } }]);
    const result = (await changeMailboxes.handler(fakeConnection(fetch), {
      accountId: "a1",
      messageId: "m1",
      add: ["mb-arch"],
      remove: ["mb-inbox"],
    })) as { id: string; generation: number };
    expect(result.generation).toBe(11);
    expect((requests[0]?.body as { command: unknown }).command).toEqual({
      changeMailboxes: {
        accountId: "a1",
        messageId: "m1",
        add: ["mb-arch"],
        remove: ["mb-inbox"],
      },
    });

    await expect(
      Promise.resolve(
        changeMailboxes.handler(fakeConnection(fetch), { accountId: "a1", messageId: "m1" }),
      ),
    ).rejects.toThrow("at least one mailbox");
  });

  test("set_keywords composes the typed intent and returns {id, generation}", async () => {
    const { fetch, requests } = fakeFetch([{ status: 200, json: { generation: 42 } }]);
    const result = (await setKeywords.handler(fakeConnection(fetch), {
      accountId: "a1",
      messageId: "m1",
      add: ["$flagged"],
    })) as { id: string; generation: number };
    expect(result.generation).toBe(42);
    expect(result.id).toMatch(/^[0-9A-HJKMNP-TV-Z]{26}$/);
    const body = requests[0]?.body as { id: string; command: unknown };
    expect(requests[0]?.url).toBe("http://127.0.0.1:9/command");
    expect(body.command).toEqual({
      setKeywords: {
        accountId: "a1",
        messageId: "m1",
        change: { add: ["$flagged"], remove: [] },
      },
    });
  });

  test("set_keywords with nothing to change is rejected before the wire", async () => {
    const { fetch, requests } = fakeFetch([]);
    await expect(
      Promise.resolve(
        setKeywords.handler(fakeConnection(fetch), { accountId: "a1", messageId: "m1" }),
      ),
    ).rejects.toThrow("at least one keyword");
    expect(requests).toHaveLength(0);
  });

  test("reply reads the original, then sends with threading headers", async () => {
    const { fetch, requests } = fakeFetch([
      {
        status: 200,
        json: {
          generation: 5,
          data: {
            summary: {
              subject: "Plan",
              fromName: "Alice",
              fromEmail: "alice@example.com",
              rfcMessageId: "<orig@x>",
              inReplyTo: "<earlier@x>",
            },
          },
        },
      },
      { status: 200, json: { generation: 6 } },
    ]);
    const result = (await reply.handler(fakeConnection(fetch), {
      accountId: "a1",
      messageId: "m1",
      body: "sounds good",
    })) as { id: string; generation: number };
    expect(result.generation).toBe(6);

    expect(requests[0]?.url).toContain("/query");
    expect(requests[0]?.body).toEqual({
      messageDetail: { accountId: "a1", messageId: "m1" },
    });

    const command = (requests[1]?.body as { command: { send: { request: Record<string, unknown> } } })
      .command;
    const request = command.send.request;
    expect(request.to).toEqual([{ name: "Alice", email: "alice@example.com" }]);
    expect(request.subject).toBe("Re: Plan");
    expect(request.inReplyTo).toBe("<orig@x>");
    expect(request.references).toBe("<earlier@x> <orig@x>");
    expect(request.body).toBe("sounds good");
  });

  test("parseRecipient handles named and bare addresses", () => {
    expect(parseRecipient("Alice <alice@example.com>")).toEqual({
      name: "Alice",
      email: "alice@example.com",
    });
    expect(parseRecipient("bob@example.com")).toEqual({
      name: null,
      email: "bob@example.com",
    });
  });
});
