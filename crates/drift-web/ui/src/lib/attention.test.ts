import { expect, test } from "bun:test";
import type { PermissionRequest } from "../acp/client";
import { t } from "../strings";
import { attentionKey, noticeFor, titleWith } from "./attention";

const request = (over: Partial<PermissionRequest>) =>
  ({ toolName: "shell_exec", title: "Run ls", approvalId: "a1", toolCallId: "c1", ...over }) as PermissionRequest;

test("the tab title counts what is waiting", () => {
  expect(titleWith("drift", 0)).toBe("drift");
  expect(titleWith("drift", 2)).toBe("(2) drift");
});

test("questions and permissions are worded apart, and long titles are cut", () => {
  expect(noticeFor(request({ toolName: "ask_user" })).title).toBe(t.notifyQuestion);
  expect(noticeFor(request({})).title).toBe(t.notifyPermission);
  expect(noticeFor(request({ title: "x".repeat(500) })).body.length).toBe(120);
});

test("a request keeps its key when it is sent again", () => {
  expect(attentionKey(request({}))).toBe("a1");
  expect(attentionKey(request({ approvalId: null }))).toBe("c1");
});
