import { describe, expect, test } from "bun:test";
import { mount, settle } from "../test/mount";
import { Table } from "./Table";

interface Row {
  alias: string;
  assignment: string;
}

const COLUMNS = [
  {
    key: "alias",
    header: "Alias",
    cellClassName: "font-medium text-fg",
    render: (row: Row) => row.alias,
  },
  {
    key: "assignment",
    header: "Assignment",
    cellClassName: "text-fg-3",
    render: (row: Row) => row.assignment,
  },
];

const ROWS: Row[] = [
  { alias: "fast-chat", assignment: "fast-chat" },
  { alias: "deep-think", assignment: "deep" },
];

describe("Table primitive (W4-06)", () => {
  test("default density: scoped headers, bordered wrapper, row cells in order", async () => {
    const view = mount(<Table columns={COLUMNS} rows={ROWS} keyOf={(row) => row.alias} />);
    try {
      await settle();
      const headers = [...view.container.querySelectorAll("th")];
      expect(headers.map((th) => th.textContent)).toEqual(["Alias", "Assignment"]);
      expect(headers.every((th) => th.getAttribute("scope") === "col")).toBe(true);
      // Body cell classes must not leak into headers.
      expect(headers[0].className).not.toContain("text-fg");
      const cells = [...view.container.querySelectorAll("tbody td")].map((td) => td.textContent);
      expect(cells).toEqual(["fast-chat", "fast-chat", "deep-think", "deep"]);
      const wrapper = view.container.querySelector("div");
      expect(wrapper?.className).toContain("overflow-x-auto");
      expect(wrapper?.className).toContain("border-line");
    } finally {
      view.unmount();
    }
  });

  test("framed={false}: no bordered wrapper, header stays muted without surface", async () => {
    const view = mount(
      <Table framed={false} columns={COLUMNS} rows={ROWS} keyOf={(row) => row.alias} />,
    );
    try {
      await settle();
      const thead = view.container.querySelector("thead");
      expect(thead?.className).toContain("text-mute");
      expect(thead?.className).not.toContain("bg-surface");
      expect(view.container.querySelector("div")?.className).not.toContain("border");
    } finally {
      view.unmount();
    }
  });

  test("compact density: sr-only caption renders, bottom-border rows", async () => {
    const view = mount(
      <Table
        density="compact"
        caption="Throughput by bucket, tokens per second"
        columns={COLUMNS}
        rows={ROWS}
        keyOf={(row) => row.alias}
      />,
    );
    try {
      await settle();
      const caption = view.container.querySelector("caption");
      expect(caption?.textContent).toBe("Throughput by bucket, tokens per second");
      expect(caption?.className).toContain("sr-only");
      const headers = [...view.container.querySelectorAll("th")];
      expect(headers.every((th) => th.getAttribute("scope") === "col")).toBe(true);
    } finally {
      view.unmount();
    }
  });

  test("empty rows render headers with an empty body (callers own empty states)", async () => {
    const view = mount(<Table columns={COLUMNS} rows={[]} keyOf={(row: Row) => row.alias} />);
    try {
      await settle();
      expect(view.container.querySelectorAll("th")).toHaveLength(2);
      expect(view.container.querySelectorAll("tbody tr")).toHaveLength(0);
    } finally {
      view.unmount();
    }
  });
});
