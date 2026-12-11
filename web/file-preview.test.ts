import { expect, test } from "bun:test";
import { chatMarkdown, fileContent, localFilePath } from "./file-preview";

test("recognizes file links without treating web links as paths", () => {
  expect(localFilePath("/tmp/Model%20chooser.png")).toBe("/tmp/Model chooser.png");
  expect(localFilePath("file:///tmp/Model%20chooser.png")).toBe("/tmp/Model chooser.png");
  expect(localFilePath("README.md:23:4")).toBe("README.md");
  expect(localFilePath("/tmp/report%3A23")).toBe("/tmp/report:23");
  for (const href of ["https://example.com", "//example.com/logo.png", "#section", "file://other-host/path", "javascript:alert(1)"]) {
    expect(localFilePath(href)).toBeNull();
  }
});

test("local Markdown images wait for a click and web images keep their URLs", () => {
  const html = chatMarkdown.parse("![screenshot](/tmp/test.png) ![logo](https://example.com/logo.png)", { async: false });
  expect(html).toContain('data-file-preview="%2Ftmp%2Ftest.png"');
  expect(html).not.toContain('src="/tmp/test.png"');
  expect(html).toContain('src="https://example.com/logo.png"');
});

test("HTML is plain preview text and binary files fall back to download", () => {
  expect(fileContent("index.html", btoa("<script>run()</script>")).text).toBe("<script>run()</script>");
  expect(fileContent("binary.dat", btoa("\x00\xff")).text).toBeNull();
  expect(fileContent("sample.png", "").blob.type).toBe("image/png");
});
