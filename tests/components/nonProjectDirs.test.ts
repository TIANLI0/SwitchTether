import { readFileSync } from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";
import { isNonProjectDir } from "@/components/remote/nonProjectDirs";
import { groupSessionsByProject } from "@/components/sessions/utils";
import type { SessionMeta } from "@/types";

const fixture = JSON.parse(
  readFileSync(
    path.resolve(__dirname, "../../protocol/fixtures/non_project_dirs.json"),
    "utf8",
  ),
) as { nonProject: string[]; project: { cwd: string; project: string }[] };

describe("non-project directories (SwitchTether)", () => {
  it("matches the Remote Core and Android rule", () => {
    for (const cwd of fixture.nonProject) {
      expect(isNonProjectDir(cwd), cwd).toBe(true);
    }
    for (const { cwd } of fixture.project) {
      expect(isNonProjectDir(cwd), cwd).toBe(false);
    }
  });

  it("folds home, temp and folder-less sessions into one group, last", () => {
    const s = (
      sessionId: string,
      projectDir: string | undefined,
      lastActiveAt: number,
    ): SessionMeta => ({
      providerId: "claude",
      sessionId,
      projectDir,
      lastActiveAt,
    });
    const groups = groupSessionsByProject(
      [
        s("home", "C:\\Users\\me", 90),
        s("tmp", "C:\\Users\\me\\AppData\\Local\\Temp\\tmpAb12", 80),
        s("app", "D:\\dev\\app", 10),
        s("none", undefined, 70),
        s("chat", "C:\\Users\\me\\Documents\\Codex\\2026-11-30\\idea", 5),
      ],
      "无项目会话",
      "Codex 聊天",
    );
    expect(
      groups.map((g) => [g.label, g.sessions.map((x) => x.sessionId)]),
    ).toEqual([
      ["app", ["app"]],
      ["Codex 聊天", ["chat"]],
      ["无项目会话", ["home", "tmp", "none"]],
    ]);
    expect(groups[2].projectDir).toBeNull();
  });
});
