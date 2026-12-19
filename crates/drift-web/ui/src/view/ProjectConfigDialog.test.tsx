import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import type { ProjectRecord } from "../acp/client";
import { ProjectConfigDialog, validateProjectConfigForm } from "./ProjectConfigDialog";

const sampleProject: ProjectRecord = {
  id: "proj-1",
  canonicalDir: "/srv/alpha",
  name: "Alpha",
  description: "API",
  createdAt: "2026-12-19T00:00:00Z",
  updatedAt: "2026-12-19T00:00:00Z",
  archived: false,
  revision: 2,
  config: {
    instructions: "Keep PRs small.",
    skills: ["lint"],
    mcpServers: ["github"],
    defaultProvider: "anthropic",
  },
};

describe("ProjectConfigDialog", () => {
  test("renders existing overrides and inheritance guidance", () => {
    const html = renderToStaticMarkup(
      <ProjectConfigDialog
        project={sampleProject}
        availableProviders={["anthropic", "openai"]}
        onClose={() => {}}
        onSubmit={async () => sampleProject}
      />,
    );
    expect(html).toContain("Project configuration");
    expect(html).toContain("Keep PRs small.");
    expect(html).toContain("lint");
    expect(html).toContain("github");
    expect(html).toContain("anthropic");
    expect(html).toContain("Never paste API keys or secrets here.");
  });

  test("rejects secret-like values and path traversal references", () => {
    expect(
      validateProjectConfigForm({
        instructions: "",
        skills: "",
        mcpServers: "",
        defaultProvider: "sk-12345",
        defaultModel: "",
      }),
    ).toContain("secret");
    expect(
      validateProjectConfigForm({
        instructions: "",
        skills: "../bad",
        mcpServers: "",
        defaultProvider: "",
        defaultModel: "",
      }),
    ).toContain("Invalid skill reference");
    expect(
      validateProjectConfigForm({
        instructions: "ok",
        skills: "lint, test",
        mcpServers: "github",
        defaultProvider: "anthropic",
        defaultModel: "claude",
      }),
    ).toBeNull();
  });
});
