import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { Banner } from "./Banner";
import { Button } from "./Button";
import { Card } from "./Card";
import { Field } from "./Field";
import { Progress } from "./Progress";

describe("Button", () => {
  test("pending renders aria-busy and disabled", () => {
    const html = renderToStaticMarkup(<Button pending>Save</Button>);
    expect(html).toContain('aria-busy="true"');
    expect(html).toContain("disabled");
    expect(html).toContain("Save");
  });

  test("disabled renders disabled without aria-busy", () => {
    const html = renderToStaticMarkup(<Button disabled>Save</Button>);
    expect(html).toContain("disabled");
    expect(html).not.toContain("aria-busy");
  });

  test("variants use semantic tokens", () => {
    expect(renderToStaticMarkup(<Button variant="primary">A</Button>)).toContain("bg-inverse");
    expect(renderToStaticMarkup(<Button variant="ghost">B</Button>)).toContain("bg-raised");
    expect(renderToStaticMarkup(<Button variant="danger">C</Button>)).toContain("bg-err-deep");
  });
});

describe("Banner", () => {
  test("err tone is an alert with err tokens", () => {
    const html = renderToStaticMarkup(<Banner tone="err">Boom</Banner>);
    expect(html).toContain('role="alert"');
    expect(html).toContain("border-err-line");
    expect(html).toContain("Boom");
  });

  test("info tone is a status", () => {
    const html = renderToStaticMarkup(<Banner tone="info">FYI</Banner>);
    expect(html).toContain('role="status"');
  });
});

describe("Card / Field / Progress", () => {
  test("Card renders the surface panel classes plus caller class", () => {
    const html = renderToStaticMarkup(<Card className="mt-6">Body</Card>);
    expect(html).toContain("border-line");
    expect(html).toContain("bg-surface");
    expect(html).toContain("mt-6");
  });

  test("Field renders the mute label text with its control", () => {
    const html = renderToStaticMarkup(
      <Field label="Title">
        <input aria-label="x" />
      </Field>,
    );
    expect(html).toContain("text-mute");
    expect(html).toContain("Title");
    expect(html).toContain("<input");
  });

  test("Progress exposes value and width", () => {
    const html = renderToStaticMarkup(<Progress label="Used" percent={42} />);
    expect(html).toContain('role="progressbar"');
    expect(html).toContain('aria-valuenow="42"');
    expect(html).toContain("width:42%");
    expect(html).toContain("bg-info-fill");
  });

  test("Progress renders null percent as 0", () => {
    const html = renderToStaticMarkup(<Progress label="Used" percent={null} />);
    expect(html).toContain('aria-valuenow="0"');
    expect(html).toContain("width:0%");
  });
});
