import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { Markdown } from "./Markdown";
import { fileAddress } from "./MessageImage";

const file = { path: "x", binary: true, truncated: false, size: 1, content: "QQ==", mimeType: "image/png", encoding: "base64" as const };

describe("pictures in messages", () => {
  test("a file is shown by what the server says it is, and only a whole picture", () => {
    expect(fileAddress(file)).toBe("data:image/png;base64,QQ==");
    expect(fileAddress({ ...file, mimeType: "image/svg+xml", content: "<svg/>" })).toBe("data:image/svg+xml;base64,PHN2Zy8+");
    expect(fileAddress({ ...file, truncated: true })).toBeNull();
    expect(fileAddress({ ...file, mimeType: "text/html" })).toBeNull();
  });

  test("without a project to read from, a file stays text", () => {
    const html = renderToStaticMarkup(<Markdown source="![chart](out/c.png)" />);
    expect(html).toContain("[image: chart — out/c.png]");
    expect(html).not.toContain("<img");
  });

  test("a table has its own copy buttons", () => {
    const html = renderToStaticMarkup(<Markdown source={"| a |\n|---|\n| 1 |"} />);
    expect(html.match(/Copy as PNG"/g)?.length).toBe(2); // label and title
  });
});
