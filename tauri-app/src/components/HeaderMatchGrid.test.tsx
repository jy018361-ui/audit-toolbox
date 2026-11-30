// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@/components/ConfirmDialog", () => ({
  confirmDialog: vi.fn(async () => true),
}));

import {
  HeaderMatchGrid,
  flattenTwoLayerHeader,
  type HeaderMatchPreview,
  type HeaderMatchingPlanJson,
} from "./HeaderMatchGrid";

function makePreview(): HeaderMatchPreview {
  return {
    template: {
      path: "C:/tmp/A.xlsx",
      name: "A.xlsx",
      sheet: "Sheet1",
      external: false,
      headers: ["日期", "凭证号", "金额"],
      detection: { headerRow: 0, headerRowsCount: 1, confidence: 0.95, needsReview: false },
      rawRows: [["日期", "凭证号", "金额"], ["2026-01-01", "记-1", "100"]],
    },
    rows: [
      {
        path: "C:/tmp/A.xlsx",
        name: "A.xlsx",
        sheet: "Sheet1",
        headers: ["日期", "凭证号", "金额"],
        detection: { headerRow: 0, headerRowsCount: 1, confidence: 0.95, needsReview: false },
        matches: [
          { target: 0, confidence: 1, reason: "名称一致" },
          { target: 1, confidence: 1, reason: "名称一致" },
          { target: 2, confidence: 1, reason: "名称一致" },
        ],
        preview: [["2026-01-01", "记-1", "100"]],
        rawRows: [["日期", "凭证号", "金额"], ["2026-01-01", "记-1", "100"]],
      },
      {
        path: "C:/tmp/B.xlsx",
        name: "B.xlsx",
        sheet: "Sheet1",
        headers: ["记账日期", "单据编号", "备注"],
        detection: { headerRow: 1, headerRowsCount: 1, confidence: 0.8, needsReview: false },
        matches: [
          { target: 0, confidence: 0.92, reason: "常见同义写法" },
          { target: 1, confidence: 0.75, reason: "相似度 75%" },
          { target: null, confidence: 0, reason: "" },
        ],
        preview: [["2026-02-01", "D-1", "回单"]],
        rawRows: [
          ["标题行"],
          ["记账日期", "单据编号", "备注"],
          ["2026-02-01", "D-1", "回单"],
        ],
      },
    ],
    aliases: [],
  };
}

it("参数页保留首行且空表标记跳过，重新匹配不为它们推断表头", async () => {
  const preview = makePreview();
  preview.rows.push({
    path: "C:/tmp/params.xlsx", name: "params.xlsx", sheet: "参数与口径",
    headers: ["原样列1", "原样列2"],
    detection: { kind: "key_value", headerRow: 0, headerRowsCount: 0, confidence: 1, needsReview: false },
    matches: [0, 1].map(() => ({ target: null, confidence: 0, reason: "无常规表头，从首行原样保留" })),
    rawRows: [["测算期间", "2025全年"], ["计算口径", "按月计算"]],
    preview: [["测算期间", "2025全年"], ["计算口径", "按月计算"]],
  }, {
    path: "C:/tmp/empty.xlsx", name: "empty.xlsx", sheet: "Sheet2", headers: [],
    detection: { kind: "empty", headerRow: 0, headerRowsCount: 1, confidence: 0, needsReview: false },
    matches: [], rawRows: [], preview: [],
  });
  const { onRematch, onConfirm } = setup(preview);
  expect(screen.getByText("无常规表头 · 原样保留")).toBeTruthy();
  expect(screen.getByText("空表 · 已跳过")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: /重新匹配/ }));
  await waitFor(() => expect(onRematch).toHaveBeenCalledTimes(2));
  fireEvent.click(screen.getByRole("button", { name: "按原列顺序导出" }));
  const plan = onConfirm.mock.calls[0][0] as HeaderMatchingPlanJson;
  const raw = plan.assignments.find(row => row.sheet === "参数与口径")!;
  expect(raw.headerRowsCount).toBe(0);
  expect(raw.headerRow).toBe(0);
  expect(raw.columns.map(c => c.target)).toEqual([0, 1]);
  expect(plan.assignments.find(row => row.path.includes("empty"))?.columns).toEqual([]);
  fireEvent.click(screen.getByRole("button", { name: "全部展开" }));
  expect(screen.getByText("测算期间")).toBeTruthy();
  expect(screen.getByText("空表，无数据可导出")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "调整后导出" }));
  await waitFor(() => expect(onConfirm).toHaveBeenCalledTimes(2));
  const adjusted = onConfirm.mock.calls[1][0] as HeaderMatchingPlanJson;
  const rawAdjusted = adjusted.assignments.find(row => row.sheet === "参数与口径")!;
  expect(rawAdjusted.headerRowsCount).toBe(0);
  expect(rawAdjusted.columns.map(c => c.target)).toEqual([null, null]);
  cleanup();
});

function setup(
  preview = makePreview(),
  extra: Partial<Parameters<typeof HeaderMatchGrid>[0]> = {},
) {
  const onConfirm = vi.fn();
  const onTemplateChange = vi.fn();
  const onExternalTemplate = vi.fn();
  const onCancel = vi.fn();
  const onRematch = vi.fn(
    async (
      _templateHeaders: string[],
      headers: string[],
      _hints?: [string, string][],
    ) =>
      headers.map((header) => {
        const index = preview.template.headers.indexOf(header);
        return {
          target: index >= 0 ? index : null,
          confidence: index >= 0 ? 1 : 0,
          reason: index >= 0 ? "名称一致" : "",
        };
      }),
  );
  render(
    <HeaderMatchGrid
      preview={preview}
      onTemplateChange={onTemplateChange}
      onExternalTemplate={onExternalTemplate}
      onRematch={onRematch}
      onCancel={onCancel}
      onConfirm={onConfirm}
      {...extra}
    />,
  );
  return { onConfirm, onTemplateChange, onExternalTemplate, onCancel, onRematch };
}

const statOf = (key: string) =>
  document.querySelector(`[data-stat="${key}"]`)?.textContent ?? "";

it("操作说明默认折叠，关键动作仍可操作且保留键盘帮助", () => {
  setup();
  const summary = screen.getByText("操作说明");
  expect(summary.closest("details")?.open).toBe(false);
  expect(screen.getByRole("button", { name: "调整后导出" })).toBeTruthy();
  expect(screen.getByRole("button", { name: "按原列顺序导出" })).toBeTruthy();
  expect(screen.queryByRole("button", { name: "下一处待确认" })).toBeNull();
  expect(screen.queryByRole("button", { name: /全部按建议执行/ })).toBeNull();
  expect(summary.closest("details")?.textContent).toContain("键盘 Tab 定位格子，Enter 确认建议");
  cleanup();
});

/** 模板第 col 列的表头单元格（drop 目标）。 */
const columnHeader = (col: number) =>
  document.querySelector(`th[data-column="${col}"]`) as HTMLElement;

/** 未匹配区第 row 行第 slot 个槽位（drop 目标）。 */
const unmatchedSlot = (row: number, slot: number) =>
  document.querySelector(`[data-drop="unm:${row}:${slot}"]`) as HTMLElement;

const confirmButton = () =>
  screen.getByRole("button", { name: "调整后导出" }) as HTMLButtonElement;

const rematchButton = () =>
  screen.getByRole("button", { name: /重新匹配/ }) as HTMLButtonElement;

/** 指针拖拽：mock elementFromPoint 命中目标格，模拟按下-移动-抬起。
 * 打包版窗口里 HTML5 DnD 被文件拖放接管吞掉，网格拖拽走指针事件，
 * 测试也必须走同一条路才测得出真实行为。 */
function pointerDrag(chip: HTMLElement, target: HTMLElement) {
  // jsdom 没有实现 elementFromPoint，先补一个占位再打桩。
  if (typeof document.elementFromPoint !== "function") {
    Object.defineProperty(document, "elementFromPoint", {
      configurable: true,
      writable: true,
      value: () => null,
    });
  }
  const spy = vi
    .spyOn(document, "elementFromPoint")
    .mockReturnValue(target as Element);
  try {
    fireEvent.pointerDown(chip, { button: 0, pointerId: 7, clientX: 10, clientY: 10 });
    fireEvent.pointerMove(chip, { pointerId: 7, clientX: 60, clientY: 40 });
    fireEvent.pointerUp(chip, { pointerId: 7, clientX: 60, clientY: 40 });
  } finally {
    spy.mockRestore();
  }
}

describe("两层表头拍平（前端本地口径）", () => {
  it("父级向右填充，父子用连字符连接", () => {
    expect(
      flattenTwoLayerHeader(["日期", "金额", "", "余额"], ["", "借方", "贷方", ""]),
    ).toEqual(["日期", "金额-借方", "金额-贷方", "余额"]);
  });
});

describe("表头匹配网格", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });
  afterEach(cleanup);

  it("模板行置顶并按绿黄红统计格子", () => {
    setup();
    expect(screen.getByText("基准")).toBeTruthy();
    // A 行 3 绿 + B 行 1 绿（别名 0.92）= 4；B 行 1 黄（0.75）；1 红（备注）。
    expect(statOf("green")).toBe("4 匹配");
    expect(statOf("yellow")).toBe("1 待确认");
    expect(statOf("unmatched")).toBe("1 未匹配");
  });

  it("未匹配区的格子拖到列上即建立映射，人工配对始终进对照表", async () => {
    const { onConfirm } = setup();
    const note = screen.getByText("备注").closest("[data-cell]") as HTMLElement;
    pointerDrag(note, columnHeader(2));
    fireEvent.click(confirmButton());
    await waitFor(() => expect(onConfirm).toHaveBeenCalled());
    const plan = onConfirm.mock.calls[0][0] as HeaderMatchingPlanJson;
    const bColumns = plan.assignments[1].columns;
    expect(bColumns[2].target).toBe(2);
    expect(bColumns[2].manual).toBe(true);
    // 对照表隐身化：没有勾选，人工配对默认随计划带回。
    expect(plan.rememberAliases).toContainEqual(["备注", "金额"]);
  });

  it("拖到已占用列直接交换而不是报错", async () => {
    const { onConfirm } = setup();
    const voucher = screen.getByText("单据编号").closest("[data-cell]") as HTMLElement;
    pointerDrag(voucher, columnHeader(0));
    await waitFor(() => screen.getByText(/已与「记账日期」交换/));
    fireEvent.click(confirmButton());
    await waitFor(() => expect(onConfirm).toHaveBeenCalled());
    const plan = onConfirm.mock.calls[0][0] as HeaderMatchingPlanJson;
    const bColumns = plan.assignments[1].columns;
    expect(bColumns[0].target).toBe(1);
    expect(bColumns[1].target).toBe(0);
  });

  it("未匹配列在本行内拖动排序，排序即输出顺序", async () => {
    const preview = makePreview();
    preview.rows[1].headers = ["记账日期", "单据编号", "备注", "附注"];
    preview.rows[1].matches = [
      { target: 0, confidence: 0.92, reason: "常见同义写法" },
      { target: 1, confidence: 0.75, reason: "相似度 75%" },
      { target: null, confidence: 0, reason: "" },
      { target: null, confidence: 0, reason: "" },
    ];
    const { onConfirm } = setup(preview);
    // 把第 4 列「附注」拖到未匹配区第 0 格（备注前面）。
    const note2 = screen.getByText("附注").closest("[data-cell]") as HTMLElement;
    pointerDrag(note2, unmatchedSlot(1, 0));
    fireEvent.click(confirmButton());
    await waitFor(() => expect(onConfirm).toHaveBeenCalled());
    const plan = onConfirm.mock.calls[0][0] as HeaderMatchingPlanJson;
    expect(plan.assignments[1].independentOrder).toEqual([3, 2]);
  });

  it("跨行拖入未匹配区不生效（排序只在本行内）", async () => {
    const preview = makePreview();
    preview.rows[1].headers = ["记账日期", "单据编号", "备注", "附注"];
    preview.rows[1].matches = [
      { target: 0, confidence: 0.92, reason: "常见同义写法" },
      { target: 1, confidence: 0.75, reason: "相似度 75%" },
      { target: null, confidence: 0, reason: "" },
      { target: null, confidence: 0, reason: "" },
    ];
    setup(preview);
    const note2 = screen.getByText("附注").closest("[data-cell]") as HTMLElement;
    // A 行（row 0）的未匹配槽位：B 行的格子拖过去应当无效。
    pointerDrag(note2, unmatchedSlot(0, 0));
    expect(statOf("unmatched")).toBe("2 未匹配");
  });

  it("右键菜单可移至未匹配区与丢弃", async () => {
    const { onConfirm } = setup();
    fireEvent.contextMenu(
      screen.getByText("记账日期").closest("[data-cell]") as HTMLElement,
    );
    fireEvent.click(screen.getByText("移至未匹配区"));
    fireEvent.contextMenu(
      screen.getByText("备注").closest("[data-cell]") as HTMLElement,
    );
    fireEvent.click(screen.getByText("丢弃此列（不合并）"));
    fireEvent.click(confirmButton());
    await waitFor(() => expect(onConfirm).toHaveBeenCalled());
    const plan = onConfirm.mock.calls[0][0] as HeaderMatchingPlanJson;
    const bColumns = plan.assignments[1].columns;
    expect(bColumns[0].target).toBeNull();
    expect(bColumns[0].discard).toBe(false);
    expect(bColumns[2].discard).toBe(true);
  });

  it("右键空白格只列出本工作表未匹配字段，选中同步预览和导出人工映射", async () => {
    const preview = makePreview();
    preview.rows[0].headers.push("其他工作表字段");
    preview.rows[0].matches.push({ target: null, confidence: 0, reason: "" });
    const { onConfirm } = setup(preview);
    fireEvent.click(screen.getByRole("button", { name: "全部展开" }));
    const empty = document.querySelector('[data-empty-match="1-2"]') as HTMLElement;
    fireEvent.contextMenu(empty, { clientX: 10000, clientY: 10000 });
    const menu = screen.getByRole("menu");
    expect(within(menu).getAllByRole("menuitem").map(item => item.textContent)).toEqual(["备注C列"]);
    expect(Number.parseFloat(menu.style.left)).toBeLessThan(window.innerWidth);
    expect(Number.parseFloat(menu.style.top)).toBeLessThan(window.innerHeight);
    fireEvent.click(within(menu).getByRole("menuitem", { name: "备注 C列" }));
    expect(screen.queryByRole("menu")).toBeNull();
    expect(statOf("unmatched")).toBe("1 未匹配");
    const mapped = document.querySelector('[data-cell="1-2"]') as HTMLElement;
    expect(mapped.closest("td")?.getAttribute("data-drop")).toBe("col:2");
    const previewCell = mapped.closest("tr")?.nextElementSibling?.children[3];
    expect(previewCell?.textContent).toContain("回单");
    fireEvent.click(confirmButton());
    await waitFor(() => expect(onConfirm).toHaveBeenCalled());
    const plan = onConfirm.mock.calls[0][0] as HeaderMatchingPlanJson;
    expect(plan.assignments[1].columns[2]).toMatchObject({ target: 2, manual: true, discard: false });
    expect(plan.rememberAliases).toContainEqual(["备注", "金额"]);
  });

  it("空白格菜单按右侧顺序区分重名列，并排除丢弃字段", async () => {
    const preview = makePreview();
    preview.rows[1].headers.push("备注", "丢弃字段");
    preview.rows[1].matches.push(...[0, 1].map(() => ({ target: null, confidence: 0, reason: "" })));
    const { onConfirm } = setup(preview);
    fireEvent.contextMenu(document.querySelector('[data-cell="1-4"]') as HTMLElement);
    fireEvent.click(screen.getByText("丢弃此列（不合并）"));
    pointerDrag(document.querySelector('[data-cell="1-3"]') as HTMLElement, unmatchedSlot(1, 0));
    fireEvent.contextMenu(document.querySelector('[data-empty-match="1-2"]') as HTMLElement);
    const menu = screen.getByRole("menu");
    expect(within(menu).getAllByRole("menuitem").map(item => item.textContent)).toEqual(["备注D列", "备注C列"]);
    fireEvent.click(within(menu).getByRole("menuitem", { name: "备注 D列" }));
    fireEvent.click(confirmButton());
    await waitFor(() => expect(onConfirm).toHaveBeenCalled());
    const plan = onConfirm.mock.calls[0][0] as HeaderMatchingPlanJson;
    expect(plan.assignments[1].columns[3].target).toBe(2);
    expect(plan.assignments[1].columns[2].target).toBeNull();
    expect(plan.assignments[1].columns[4].discard).toBe(true);
  });

  it("空白格支持键盘打开和退出，无候选时提示且忙碌时不开放匹配", () => {
    setup();
    const empty = document.querySelector('[data-empty-match="1-2"]') as HTMLElement;
    fireEvent.keyDown(empty, { key: "Enter" });
    const candidate = screen.getByRole("menuitem", { name: "备注 C列" });
    expect(document.activeElement).toBe(candidate);
    fireEvent.keyDown(candidate, { key: "Escape" });
    expect(screen.queryByRole("menu")).toBeNull();
    expect(document.activeElement).toBe(empty);
    fireEvent.contextMenu(document.querySelector('[data-cell="1-2"]') as HTMLElement);
    fireEvent.click(screen.getByText("丢弃此列（不合并）"));
    fireEvent.contextMenu(empty);
    expect(screen.getByText("本工作表没有未匹配字段")).toBeTruthy();
    expect(screen.queryByRole("menuitem")).toBeNull();
    fireEvent.click(document.querySelector(".hmg-overlay") as HTMLElement);
    expect(screen.queryByRole("menu")).toBeNull();
    cleanup();
    setup(makePreview(), { busy: true });
    fireEvent.contextMenu(document.querySelector('[data-empty-match="1-2"]') as HTMLElement);
    expect(screen.queryByRole("menu")).toBeNull();
  });

  it("按原列顺序导出忽略匹配丢弃与模板移除，保留表头定位及宽表尾列", () => {
    const preview = makePreview();
    preview.rows[1].headers.push("尾列");
    preview.rows[1].matches.push({ target: null, confidence: 0, reason: "" });
    const { onConfirm } = setup(preview);
    fireEvent.contextMenu(screen.getByText("备注").closest("[data-cell]") as HTMLElement);
    fireEvent.click(screen.getByText("丢弃此列（不合并）"));
    fireEvent.contextMenu(columnHeader(2));
    fireEvent.click(screen.getByText("移出此模板列（重新匹配后生效）"));
    fireEvent.click(screen.getByRole("button", { name: "按原列顺序导出" }));
    const plan = onConfirm.mock.calls[0][0] as HeaderMatchingPlanJson;
    expect(plan.templateHeaders).toEqual(["日期", "凭证号", "金额", "尾列"]);
    expect(plan.originalOrder).toBe(true);
    expect(plan.rememberAliases).toEqual([]);
    expect(plan.assignments[1]).toMatchObject({ headerRow: 1, headerRowsCount: 1 });
    expect(plan.assignments[1].columns.map((column) => column.target)).toEqual([0, 1, 2, 3]);
    expect(plan.assignments[1].columns.every((column) => !column.discard)).toBe(true);
  });

  it("确认时生成带表头识别信息与独立列顺序的合并计划", async () => {
    const { onConfirm } = setup();
    fireEvent.click(confirmButton());
    await waitFor(() => expect(onConfirm).toHaveBeenCalled());
    const plan = onConfirm.mock.calls[0][0] as HeaderMatchingPlanJson;
    expect(plan.templatePath).toBe("C:/tmp/A.xlsx");
    expect(plan.templateHeaders).toEqual(["日期", "凭证号", "金额"]);
    expect(plan.rememberAliases).toEqual([]);
    const b = plan.assignments[1];
    expect(b.path).toBe("C:/tmp/B.xlsx");
    expect(b.headerRow).toBe(1);
    expect(b.headerRowsCount).toBe(1);
    expect(b.headers).toEqual(["记账日期", "单据编号", "备注"]);
    expect(b.independentOrder).toEqual([2]);
    expect(b.columns[0]).toMatchObject({ source: 0, target: 0 });
    expect(b.columns[2]).toMatchObject({ source: 2, target: null, discard: false });
  });

  it("移出模板列延迟清除：格子先不动，重新匹配后才清走", async () => {
    const { onConfirm } = setup();
    fireEvent.contextMenu(columnHeader(2));
    fireEvent.click(screen.getByText("移出此模板列（重新匹配后生效）"));
    // A 行配在「金额」上的格子原地不动，统计仍是 4 绿。
    expect(statOf("green")).toBe("4 匹配");
    fireEvent.click(rematchButton());
    await waitFor(() => expect(statOf("green")).toBe("3 匹配"));
    expect(statOf("unmatched")).toBe("2 未匹配");
    fireEvent.click(confirmButton());
    await waitFor(() => expect(onConfirm).toHaveBeenCalled());
    const plan = onConfirm.mock.calls[0][0] as HeaderMatchingPlanJson;
    expect(plan.templateHeaders).toEqual(["日期", "凭证号"]);
    expect(plan.assignments[0].columns[2].target).toBeNull();
    expect(plan.assignments[0].independentOrder).toEqual([2]);
  });

  it("重新匹配以人工配对为教材，只补未匹配列", async () => {
    const { onRematch } = setup();
    // 教材：把 B 的「备注」人工拖到金额列。
    const note = screen.getByText("备注").closest("[data-cell]") as HTMLElement;
    pointerDrag(note, columnHeader(2));
    expect(statOf("unmatched")).toBe("0 未匹配");
    // 再把 A 的「金额」移到未匹配区，制造一个待补列。
    fireEvent.contextMenu(
      document.querySelector('[data-cell="0-2"]') as HTMLElement,
    );
    fireEvent.click(screen.getByText("移至未匹配区"));
    expect(statOf("green")).toBe("4 匹配");
    fireEvent.click(rematchButton());
    await waitFor(() => expect(statOf("green")).toBe("5 匹配"));
    // 教材提示逐行下发；A 的金额按名称一致补回，B 的备注维持人工配对。
    expect(onRematch).toHaveBeenNthCalledWith(
      1,
      ["日期", "凭证号", "金额"],
      ["日期", "凭证号", "金额"],
      [["备注", "金额"]],
    );
  });

  it("展开数据预览并人工修正表头行后自动重跑机器匹配", async () => {
    const { onRematch } = setup();
    fireEvent.click(screen.getAllByRole("button", { name: "展开数据预览" })[1]);
    expect(screen.getByText("回单")).toBeTruthy();
    const input = screen.getByLabelText("表头所在行号") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "3" } });
    fireEvent.click(screen.getAllByText("✎ 修改")[0]);
    await waitFor(() =>
      expect(screen.getByText(/机器匹配已按新表头重跑/)).toBeTruthy(),
    );
    expect(onRematch).toHaveBeenCalledWith(
      ["日期", "凭证号", "金额"],
      ["2026-02-01", "D-1", "回单"],
      [],
    );
    // 新表头三列与模板无同名，重跑后全部回到未匹配。
    expect(statOf("unmatched")).toBe("3 未匹配");
  });

  it("预览按匹配列排列，保留空槽并跟随拖动交换和未匹配区排序", () => {
    const preview = makePreview();
    preview.rows[1].headers = ["备注", "单据编号", "记账日期", "附注"];
    preview.rows[1].matches = [
      { target: null, confidence: 0, reason: "" },
      { target: 1, confidence: 1, reason: "名称一致" },
      { target: 0, confidence: 1, reason: "名称一致" },
      { target: null, confidence: 0, reason: "" },
    ];
    preview.rows[1].preview = [["回单", "D-1", "2026-02-01", "补充说明"], ["", "D-2"]];
    setup(preview);
    fireEvent.click(screen.getAllByRole("button", { name: "展开数据预览" })[1]);
    const cells = () => [...document.querySelectorAll(".hmg-preview-slot")];
    const headers = () => cells().map((cell) => cell.querySelector("strong")?.textContent ?? "");
    expect(headers()).toEqual(["记账日期", "单据编号", "", "备注", "附注"]);
    expect(cells()[0].querySelector("span")?.textContent).toBe("2026-02-01");
    // 缺失值仍占一行，防止同一条记录的其他列向上错位。
    expect([...cells()[0].querySelectorAll("span")].map((span) => span.textContent)).toEqual([
      "2026-02-01", "",
    ]);
    pointerDrag(document.querySelector('[data-cell="1-1"]') as HTMLElement, columnHeader(0));
    expect(headers()).toEqual(["单据编号", "记账日期", "", "备注", "附注"]);
    expect(cells()[0].querySelector("span")?.textContent).toBe("D-1");
    pointerDrag(document.querySelector('[data-cell="1-3"]') as HTMLElement, unmatchedSlot(1, 0));
    expect(headers()).toEqual(["单据编号", "记账日期", "", "附注", "备注"]);
    expect(cells()[3].querySelector("span")?.textContent).toBe("补充说明");
  });

  it("改模板表头行只同步模板来源，其他文件保留各自的行号和字段", async () => {
    const preview = makePreview();
    preview.template.detection.needsReview = true;
    preview.template.rawRows = [["标题"], ["日期", "凭证号", "金额"], ["2026-01-01", "记-1", "100"]];
    preview.rows[0].rawRows = preview.template.rawRows;
    const { onConfirm, onRematch } = setup(preview);
    const editor = document.querySelector(".hmg-template-review") as HTMLElement;
    fireEvent.change(editor.querySelector("input")!, { target: { value: "2" } });
    fireEvent.click(editor.querySelector("button")!);
    await waitFor(() => expect(onRematch).toHaveBeenCalledTimes(2));
    expect(onRematch).toHaveBeenLastCalledWith(
      ["日期", "凭证号", "金额"], ["记账日期", "单据编号", "备注"], [],
    );
    fireEvent.click(screen.getByRole("button", { name: "按原列顺序导出" }));
    const plan = onConfirm.mock.calls[0][0] as HeaderMatchingPlanJson;
    expect(plan.assignments[0].headerRow).toBe(1);
    expect(plan.assignments[1]).toMatchObject({ headerRow: 1, headers: ["记账日期", "单据编号", "备注"] });
  });

  it("手动移入未匹配区的列计入未匹配而不是匹配", async () => {
    setup();
    fireEvent.contextMenu(
      screen.getByText("记账日期").closest("[data-cell]") as HTMLElement,
    );
    fireEvent.click(screen.getByText("移至未匹配区"));
    // 记账日期原是机器绿：移走后绿 4→3，未匹配 1→2，核对时不被匹配数误导。
    expect(statOf("green")).toBe("3 匹配");
    expect(statOf("unmatched")).toBe("2 未匹配");
  });

  it("同文件同表头的两张 Sheet，改基准表头行只更新所选 Sheet", async () => {
    const preview = makePreview();
    preview.rows[1] = { ...preview.rows[0], sheet: "第二张", rawRows: [
      ["日期", "凭证号", "金额"], ["记账日期", "单据编号", "借方金额"], ["2026-02-01", "记-2", "200"],
    ] };
    preview.template.sheet = "第二张";
    preview.template.rawRows = preview.rows[1].rawRows;
    preview.template.detection.needsReview = true;
    const { onConfirm, onRematch } = setup(preview);
    const editor = document.querySelector(".hmg-template-review")!;
    fireEvent.change(editor.querySelector("input")!, { target: { value: "2" } });
    fireEvent.click(editor.querySelector("button")!);
    await waitFor(() => expect(onRematch).toHaveBeenCalledTimes(2));
    fireEvent.click(screen.getByRole("button", { name: "按原列顺序导出" }));
    const plan = onConfirm.mock.calls[0][0] as HeaderMatchingPlanJson;
    expect(plan.assignments[0]).toMatchObject({ sheet: "Sheet1", headerRow: 0, headers: ["日期", "凭证号", "金额"] });
    expect(plan.assignments[1]).toMatchObject({ sheet: "第二张", headerRow: 1, headers: ["记账日期", "单据编号", "借方金额"] });
    expect(plan.templateHeaders).toEqual(["记账日期", "单据编号", "借方金额"]);
  });

  it("一键展开与收起全部", () => {
    setup();
    fireEvent.click(screen.getByRole("button", { name: "全部展开" }));
    expect(screen.getAllByText("回单").length).toBeGreaterThan(0);
    fireEvent.click(screen.getByRole("button", { name: "全部收起" }));
    expect(screen.queryByText("回单")).toBeNull();
  });

  it("文件名右键按文件和 Sheet 设为基准", () => {
    const { onTemplateChange } = setup();
    const fileCells = document.querySelectorAll(".hmg-file-cell");
    fireEvent.contextMenu(fileCells[2] as HTMLElement);
    fireEvent.click(screen.getByRole("button", { name: "设为基准" }));
    expect(onTemplateChange).toHaveBeenCalledWith("C:/tmp/B.xlsx", "Sheet1");
  });

  it("同一文件不同 Sheet 可切换，只有当前 Sheet 显示当前基准", () => {
    const preview = makePreview();
    preview.rows[1].path = preview.rows[0].path;
    preview.rows[1].name = preview.rows[0].name;
    preview.rows[1].sheet = "新增清单";
    const { onTemplateChange } = setup(preview);
    const cells = document.querySelectorAll("tbody tr:not(.hmg-template-row) .hmg-file-cell");
    fireEvent.contextMenu(cells[0]);
    expect((screen.getByRole("button", { name: "当前基准" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.contextMenu(cells[1].querySelector(".hmg-sheet-tag")!);
    fireEvent.click(screen.getByRole("button", { name: "设为基准" }));
    expect(onTemplateChange).toHaveBeenCalledWith("C:/tmp/A.xlsx", "新增清单");
  });

  it("键盘菜单可切换 Sheet，预览加载时禁止再次切换", () => {
    const { onTemplateChange } = setup(makePreview(), { busy: true });
    const cell = screen.getByLabelText("B.xlsx / Sheet1，右键设为基准");
    fireEvent.keyDown(cell, { key: "F10", shiftKey: true });
    const button = screen.getByRole("button", { name: "设为基准" }) as HTMLButtonElement;
    expect(button.disabled).toBe(true);
    fireEvent.click(button);
    expect(onTemplateChange).not.toHaveBeenCalled();
  });

  it("右上角展示基准 Sheet 并保留外部文件入口，不再提供文件下拉", () => {
    const { onExternalTemplate } = setup();
    expect(screen.getByText("当前基准：A.xlsx / Sheet1")).toBeTruthy();
    expect(document.querySelector(".hmg-template select")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "选择外部基准…" }));
    expect(onExternalTemplate).toHaveBeenCalled();
  });

  it("导入对照表后展示结果提示", async () => {
    setup(makePreview(), {
      onImportAliases: vi.fn(async () => "已导入 3 条对照；点「重新匹配」即可按新对照生效"),
    });
    fireEvent.click(screen.getByRole("button", { name: /导入对照表/ }));
    await waitFor(() =>
      expect(screen.getByText(/已导入 3 条对照/)).toBeTruthy(),
    );
  });

  it("模板列头拖到未匹配区即移出该列", async () => {
    setup();
    pointerDrag(columnHeader(2), unmatchedSlot(1, 0));
    expect(statOf("green")).toBe("4 匹配");
    await waitFor(() =>
      expect(screen.getByText(/模板列已移出/)).toBeTruthy(),
    );
  });
});
