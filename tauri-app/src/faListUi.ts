import {
  AUTO_ACCEPT_LLM_CONFIDENCE,
  isVisibleLlmReviewConfidence,
  shouldAutoAcceptLlmReview,
} from "@/llmReviewConfidence";

export function shouldShowFaAdditionFields(additionMethod?: string): boolean {
  return Boolean(additionMethod?.trim());
}

/// Whether 步骤2 的「应用补充映射并继续」可以点。
///
/// A supplement does not have to be a separate workbook.  When file2 itself
/// carries 新增方式/新增日期, step 1 already mapped them and the 新增清单 is in
/// effect complete — requiring a browsed file path here left the primary button
/// greyed out and pushed the user onto 「无补充清单，跳过」, which *clears* that
/// mapping.  处置清单 stays genuinely optional: a period with no disposals is a
/// normal outcome, not a missing input.
export function canApplyFaSupplements(
  additionPath: string,
  disposalPath: string,
  endAdditionMethod?: string,
): boolean {
  return Boolean(
    additionPath ||
      disposalPath ||
      shouldShowFaAdditionFields(endAdditionMethod),
  );
}

/// 一张补充清单是否已完成 Sheet 选择并读取（自动与手动复核共用的最小判断）。
export function faSupplementSideReviewReady(
  config: { path: string; sheet: string },
  info?: { sheets: string[]; selectedSheet?: string },
): boolean {
  return Boolean(
    config.path &&
      info &&
      (!info.sheets.length ||
        (config.sheet && info.selectedSheet === config.sheet)),
  );
}

/// Whether 步骤2 的「重新复核补充清单」可以点。
///
/// 自动复核对新增、处置两张表保持「都就绪后统一触发」，避免单张表抢跑、
/// 另一张随后加入时重复复核；但手动复核只要求已加载的表都完成读取——
/// 本期只有处置清单（如资产减少业务查询导出）时同样能手动发起 LLM 复核。
export function faSupplementManualReviewReady(
  addition: { path: string; sheet: string },
  disposal: { path: string; sheet: string },
  additionInfo?: { sheets: string[]; selectedSheet?: string },
  disposalInfo?: { sheets: string[]; selectedSheet?: string },
): boolean {
  return Boolean(
    (addition.path || disposal.path) &&
      (!addition.path ||
        faSupplementSideReviewReady(addition, additionInfo)) &&
      (!disposal.path || faSupplementSideReviewReady(disposal, disposalInfo)),
  );
}

export function isFaMatchDisabled(
  hasInspection: boolean,
  businessJobBusy: boolean,
): boolean {
  // LLM review is advisory and must never lock the deterministic merge path.
  return !hasInspection || businessJobBusy;
}

/// 主清单读取完成后是否自动发起 LLM 复核。
///
/// 两侧工作簿的可见 Sheet 都 ≤1 张时没什么可选错，保持自动复核；任一侧
/// 多 Sheet 时自动选表可能选错（把封面/汇总页当明细），应停下来等用户
/// 确认两侧 Sheet 后手动点「读表并复核」。
export function shouldAutoReviewFaInspection(
  beginSheetCount: number,
  endSheetCount: number,
): boolean {
  return beginSheetCount <= 1 && endSheetCount <= 1;
}

export function faOutputPathAfterSourceSelection(
  currentOutputPath: string,
  previousSourcePath: string,
  selectedSourcePath: string,
): string {
  // The save target is scoped to one pair of source workbooks. Carrying it to
  // another sample can overwrite (or, when Excel has it open, fail to replace)
  // the prior result. Re-selecting the same source is harmless and keeps the
  // user's explicit save choice.
  return previousSourcePath === selectedSourcePath ? currentOutputPath : "";
}

export function faParentDirectory(path: string): string {
  const index = Math.max(path.lastIndexOf("\\"), path.lastIndexOf("/"));
  if (index < 0) return "";
  // "C:\file.xlsx" -> "C:\", not "C:".
  return index === 2 && path[1] === ":" ? path.slice(0, 3) : path.slice(0, index);
}

export function faDefaultOutputName(now = new Date()): string {
  const pad = (value: number) => String(value).padStart(2, "0");
  const stamp =
    `${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}` +
    `_${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}`;
  return `FA_List_${stamp}.xlsx`;
}

/// The full path the export will write to when the user does not pick one.
///
/// Mirrors `fa::output_path` in Rust (period-end file's folder,
/// FA_List_<yyyymmdd>_<hhmmss>.xlsx).  Showing it up front is what lets the
/// export run without a save dialog while the user can still see — and change —
/// where the workbook lands.
export function faDefaultOutputPath(endPath: string, now = new Date()): string {
  const directory = faParentDirectory(endPath);
  if (!directory) return "";
  const separator = directory.endsWith("\\") || directory.endsWith("/") ? "" : "\\";
  return `${directory}${separator}${faDefaultOutputName(now)}`;
}

export function faHeaderOption(header: string): {
  value: string;
  label: string;
} {
  // Excel headers may legitimately contain leading/trailing spaces.  The raw
  // value must be preserved for the business engine, while the UI should show
  // the readable trimmed label.  Relying on an option's text as its implicit
  // value lets the browser collapse whitespace and breaks controlled selects.
  return {
    value: header,
    label: header.trim() || header,
  };
}

export function normalizeFaSuggestedMapping(
  value: unknown,
): Partial<Record<"file1" | "file2", string>> {
  if (!value || typeof value !== "object" || Array.isArray(value)) return {};
  const raw = value as Record<string, unknown>;
  const result: Partial<Record<"file1" | "file2", string>> = {};
  for (const side of ["file1", "file2"] as const) {
    const column = raw[side];
    if (typeof column === "string" && column.trim()) result[side] = column.trim();
  }
  return result;
}

// LLM 复核采用"先改后核"：判断该改就直接改，用户在变更清单里看到改前改后，
// 不认可再逐条撤销。以下逻辑负责算出改动结果和这份清单。
export const FA_LLM_ROLE_MAP: Record<string, string> = {
  company_id: "companyId",
  original_value: "originalValue",
  depreciation: "depreciation",
  category: "category",
  name: "name",
  date: "startDate",
  life: "life",
  residual: "residualRate",
  current_year_dep: "currentYearDep",
  current_year_dep_months: "currentYearDepMonths",
  addition_method: "additionMethod",
  addition_date: "additionDate",
};
// 这些字段描述本期/新增信息，只属于文件2（期末）。文件1即使列名相似也
// 不参与映射，避免脚本或 LLM 的旧建议重新把它们写回期初侧。
export const FA_FILE2_ONLY_MAPPING_KEYS = new Set([
  "currentYearDep",
  "currentYearDepMonths",
  "additionMethod",
  "additionDate",
]);
export function sanitizeFaBeginMapping(mapping: FaMappingLike): FaMappingLike {
  const result = { ...mapping };
  for (const key of FA_FILE2_ONLY_MAPPING_KEYS) delete result[key];
  return result;
}
// 文件1 不该出现只属于文件2的角色。这些下拉过去在文件1 也照样渲染，
// 只是禁用并写着"仅适用于文件2"——占了位置又永远点不动，反倒让人
// 以为文件1漏填了。这里直接把它们从该侧的角色清单里摘掉。
export function faRolesForSide<T extends readonly [string, string]>(
  side: FaSide,
  roles: readonly T[],
): T[] {
  return roles.filter(
    ([key]) => side === "end" || !FA_FILE2_ONLY_MAPPING_KEYS.has(key),
  );
}

// 一列可以同时承担多个角色（例如资产编号既是资产ID，也是资产名称/编号
// 的来源）。返回全部命中项，避免 UI 用 `find` 时只展示第一个关系。
export function faMappedRolesForColumn<T extends readonly [string, string]>(
  column: string,
  roles: readonly T[],
  mapping: Record<string, string | string[] | undefined>,
): T[] {
  const normalized = column.trim();
  return roles.filter(([key]) => {
    const value = mapping[key];
    return Array.isArray(value)
      ? value.includes(normalized)
      : String(value ?? "") === normalized;
  });
}
/// 列头映射下拉选中某角色后的结果。
///
/// 选择只做"加法"：把选中角色指到本列（单值角色自动从原列让位），
/// 本列已承担的其他角色一律保留——在"资产名称"列上再选"资产ID"应得到
/// ID＋名称双角色，而不是用 ID 顶掉名称。只有选空值（"—"）才清除本列
/// 的全部角色。multiField 是多列角色字段（主表 matchKeys、补充清单 keys），
/// 命中该角色的列即匹配键，与 keys 影子状态同步返回。
export type FaColumnRoleSelection = {
  mapping: FaMappingLike;
  keys: string[];
};
export function faSelectColumnRole(
  mapping: FaMappingLike,
  multiField: string,
  keys: string[],
  column: string,
  role: string,
  roleFields: readonly string[],
): FaColumnRoleSelection {
  const col = column.trim();
  if (!role) {
    const next: FaMappingLike = { ...mapping };
    for (const field of roleFields) {
      const value = next[field];
      if (Array.isArray(value)) {
        next[field] = value.filter((item) => item !== col);
      } else if (String(value ?? "") === col) {
        next[field] = undefined;
      }
    }
    const cleared = next[multiField];
    return {
      mapping: next,
      keys: Array.isArray(cleared) ? cleared : keys.filter((item) => item !== col),
    };
  }
  if (role === multiField) {
    const nextKeys = keys.includes(col) ? keys : [...keys, col];
    return { mapping: { ...mapping, [multiField]: nextKeys }, keys: nextKeys };
  }
  return { mapping: { ...mapping, [role]: col }, keys };
}

// 选填角色未映射：不拦流程，但要让用户知道少了什么。最典型的是文件2的
// 「本年折旧」——它不是必填，所以过去完全不提示，用户以为已经映射全了。
export function faMissingOptionalRoles<T extends readonly [string, string]>(
  side: FaSide,
  roles: readonly T[],
  requiredKeys: readonly string[],
  mapping: FaMappingLike,
): string[] {
  const required = new Set(requiredKeys);
  return faRolesForSide(side, roles)
    .filter(([key]) => !required.has(key))
    .filter(([key]) => {
      const value = mapping[key];
      return Array.isArray(value)
        ? value.length === 0
        : !String(value ?? "").trim();
    })
    .map(([, label]) => label);
}
// —— 两期组合键逐位命中结论（fa.inspect / fa.key_check 的 keyPairing）——
// begin/end 是两侧资产ID组合键按下标配对的列名，hit 表示该位键值在
// 两期清单里真实碰上（至少有一条资产能按这组键对号入座）。
export type FaKeyPairing = { begin: string; end: string; hit: boolean };

/// 把 Rust 返回的 keyPairing 顶层字段整理成可信数组：字段缺失返回
/// undefined（旧版 EXE），数组里形状不对的条目直接丢弃，避免半成品
/// 数据渲染出错误的命中徽章。
export function normalizeFaKeyPairing(
  value: unknown,
): FaKeyPairing[] | undefined {
  if (!Array.isArray(value)) return undefined;
  const entries: FaKeyPairing[] = [];
  for (const item of value) {
    if (!item || typeof item !== "object") continue;
    const entry = item as Record<string, unknown>;
    if (typeof entry.begin !== "string" || typeof entry.end !== "string") continue;
    entries.push({ begin: entry.begin, end: entry.end, hit: entry.hit === true });
  }
  return entries;
}

/// 组合键第 index 位（按下标与对方文件配对）的碰撞结论。
/// 键位没有对应数据——刚增删键位导致 keyPairing 过期、或该键位上的
/// 列已被换掉——返回 undefined，界面不渲染徽章，等 fa.key_check 刷新
/// 后自然出现；列名比对做 trim，与表头下拉按去空格列名占用的口径一致。
export function faKeyPairingAt(
  pairing: readonly FaKeyPairing[] | undefined,
  side: FaSide,
  index: number,
  key: string | undefined,
): FaKeyPairing | undefined {
  if (!pairing || index < 0 || index >= pairing.length) return undefined;
  if (key === undefined) return undefined;
  const entry = pairing[index];
  const column = side === "begin" ? entry.begin : entry.end;
  return column.trim() === key.trim() ? entry : undefined;
}

export const FA_LOW_CONFIDENCE = 0.7;
// 仅高于 75% 才自动改；明确低于可见门槛的结果直接隐藏。
export const FA_AUTO_APPLY_MIN = AUTO_ACCEPT_LLM_CONFIDENCE;
export const shouldAutoApplyFa = (confidence?: number) =>
  shouldAutoAcceptLlmReview(confidence);

/** 清空已有映射使用更高门槛；模型返回的 autoClearSafe 不作为授权依据。 */
export const shouldAutoApplyFaField = (item: { confidence?: number; action?: string }) =>
  item.action === "clear"
    ? item.confidence !== undefined && Number.isFinite(item.confidence) && item.confidence >= 0.9
    : shouldAutoApplyFa(item.confidence);
export type FaPendingSuggestion = {
  id: string;
  label: string;
  current: string;
  suggested: string;
  reason?: string;
  confidence?: number;
  apply: FaRestore | FaSupplementRestore;
};
export type FaSide = "begin" | "end";
export type FaRestore =
  | { kind: "mapping"; side: FaSide; key: string; value?: string }
  | { kind: "matchKeys"; begin: string[]; end: string[] };
export type FaMappingChange = {
  id: string;
  label: string;
  before: string;
  after: string;
  reason?: string;
  confidence?: number;
  attention: boolean;
  restore: FaRestore;
};
export type FaLlmSuggestionLike = {
  role: string;
  action?: string;
  autoClearSafe?: boolean;
  file_side?: "file1" | "file2";
  suggested_column?: string;
  confidence?: number;
  reason?: string;
  suggested_mapping?: unknown;
};
export type FaMatchReviewLike = {
  action?: string;
  confidence?: number;
  reasons?: string[];
  suggested_file1_columns?: string[];
  suggested_file2_columns?: string[];
  suggestion_reason?: string;
};
// FA 的映射对象里除了列名，还混着 matchKeys 这类数组字段，这里只改列名字段。
export type FaMappingLike = Record<string, string | string[] | undefined>;
export type FaLlmPlanInput = {
  beginMapping: FaMappingLike;
  endMapping: FaMappingLike;
  beginKeys: string[];
  endKeys: string[];
  autoApplied?: FaLlmSuggestionLike[];
  fieldReviews?: FaLlmSuggestionLike[];
  matchReview?: FaMatchReviewLike;
  autoApply?: boolean;
  roleLabels: Record<string, string>;
  /** 子工具只接受自身下拉框提供的字段角色。 */
  allowedRoleKeys?: readonly string[];
  /** 复核建议须落到预览表中实际存在的列，才可标记为已生效。 */
  headersBySide?: Partial<Record<FaSide, readonly string[]>>;
};
export type FaLlmPlan = {
  beginMapping: FaMappingLike;
  endMapping: FaMappingLike;
  beginKeys: string[];
  endKeys: string[];
  changes: FaMappingChange[];
  pending: FaPendingSuggestion[];
};

const faValueText = (value?: string | string[] | boolean | number): string => {
  if (Array.isArray(value)) {
    const items = value.map((item) => item?.trim()).filter(Boolean);
    return items.length ? items.join(" + ") : "未映射";
  }
  if (typeof value === "boolean") return value ? "是" : "否";
  if (typeof value === "number") return String(value);
  return value?.trim() ? value.trim() : "未映射";
};
const sideLabel = (side: FaSide) => (side === "begin" ? "期初" : "期末");
const normalizeFaHeader = (value: string) =>
  value.replace(/[\s_\-()/（）\[\]【】]/g, "").toLowerCase();

export function planFaLlmChanges(input: FaLlmPlanInput): FaLlmPlan {
  const mappings: Record<FaSide, FaMappingLike> = {
    begin: sanitizeFaBeginMapping(input.beginMapping),
    end: { ...input.endMapping },
  };
  // 同一字段可能被 autoApplied 和 fieldReviews 接连改动，按字段累计后只呈现净变化。
  const collected = new Map<string, FaMappingChange>();
  const record = (
    side: FaSide,
    key: string,
    column: string | undefined,
    item: { confidence?: number; reason?: string },
  ) => {
    const before = mappings[side][key];
    if (faValueText(before) === faValueText(column)) return;
    if (column === undefined) delete mappings[side][key];
    else mappings[side][key] = column;
    const id = `${side}.${key}`;
    const existing = collected.get(id);
    collected.set(id, {
      id,
      label: `${sideLabel(side)} ${input.roleLabels[key] ?? key}`,
      before: existing ? existing.before : faValueText(before),
      after: faValueText(column),
      reason: item.reason,
      confidence: item.confidence,
      attention:
        item.confidence !== undefined && item.confidence < FA_LOW_CONFIDENCE,
      restore: existing
        ? existing.restore
        : {
            kind: "mapping",
            side,
            key,
            value: typeof before === "string" ? before : undefined,
          },
    });
  };

  const pending: FaPendingSuggestion[] = [];
  const consider = (
    side: FaSide,
    key: string,
    column: string | undefined,
    item: { confidence?: number; reason?: string; action?: string; autoClearSafe?: boolean },
  ) => {
    if (!isVisibleLlmReviewConfidence(item.confidence)) return;
    if (side === "begin" && FA_FILE2_ONLY_MAPPING_KEYS.has(key)) return;
    const headers = input.headersBySide?.[side];
    if (column !== undefined && headers) {
      const candidate = column;
      const exact = headers.find((header) => header.trim() === candidate.trim());
      column = exact ?? headers.find(
        (header) => normalizeFaHeader(header) === normalizeFaHeader(candidate),
      );
      if (column === undefined) return;
    }
    const before = mappings[side][key];
    if (faValueText(before) === faValueText(column)) return;
    if (
      input.autoApply !== false &&
      shouldAutoApplyFaField(item)
    ) {
      record(side, key, column, item);
      return;
    }
    pending.push({
      id: `${side}.${key}`,
      label: `${sideLabel(side)} ${input.roleLabels[key] ?? key}`,
      current: faValueText(before),
      suggested: faValueText(column),
      reason: item.reason,
      confidence: item.confidence,
      apply: { kind: "mapping", side, key, value: column },
    });
  };

  for (const item of [
    ...(input.autoApplied ?? []),
    ...(input.fieldReviews ?? []),
  ]) {
    const key = FA_LLM_ROLE_MAP[item.role];
    if (!key || (input.allowedRoleKeys && !input.allowedRoleKeys.includes(key))) continue;
    if (item.action === "clear" && item.file_side) {
      consider(item.file_side === "file1" ? "begin" : "end", key, undefined, item);
      continue;
    }
    // suggestions 用 file_side + suggested_column，fieldReviews 用 suggested_mapping 对象
    if (item.suggested_column?.trim() && item.file_side) {
      consider(
        item.file_side === "file1" ? "begin" : "end",
        key,
        item.suggested_column.trim(),
        item,
      );
    }
    const suggested = normalizeFaSuggestedMapping(item.suggested_mapping);
    if (suggested.file1) consider("begin", key, suggested.file1, item);
    if (suggested.file2) consider("end", key, suggested.file2, item);
  }

  let beginKeys = input.beginKeys;
  let endKeys = input.endKeys;
  const match = input.matchReview;
  const suggestedBegin = match?.suggested_file1_columns ?? [];
  const suggestedEnd = match?.suggested_file2_columns ?? [];
  // 匹配键必须两侧等长才成对，否则整条建议无法执行。
  const matchApplicable =
    !!match &&
    match.action !== "keep" &&
    suggestedBegin.length > 0 &&
    suggestedBegin.length === suggestedEnd.length;
  const matchChanged =
    matchApplicable &&
    (faValueText(beginKeys) !== faValueText(suggestedBegin) ||
      faValueText(endKeys) !== faValueText(suggestedEnd));
  if (matchChanged && !isVisibleLlmReviewConfidence(match?.confidence)) {
    // 低于 60% 的匹配键猜测不展示，也不应用。
  } else if (
    matchChanged &&
    (input.autoApply === false || !shouldAutoApplyFa(match?.confidence))
  ) {
    pending.push({
      id: "matchKeys",
      label: "匹配 ID",
      current: `期初 ${faValueText(beginKeys)}；期末 ${faValueText(endKeys)}`,
      suggested: `期初 ${faValueText(suggestedBegin)}；期末 ${faValueText(suggestedEnd)}`,
      reason: match?.reasons?.join("；") || match?.suggestion_reason,
      confidence: match?.confidence,
      apply: { kind: "matchKeys", begin: suggestedBegin, end: suggestedEnd },
    });
  } else if (matchChanged) {
    collected.set("matchKeys", {
      id: "matchKeys",
      label: "匹配 ID",
      before: `期初 ${faValueText(beginKeys)}；期末 ${faValueText(endKeys)}`,
      after: `期初 ${faValueText(suggestedBegin)}；期末 ${faValueText(suggestedEnd)}`,
      reason: match?.reasons?.join("；") || match?.suggestion_reason,
      confidence: match?.confidence,
      // 匹配键决定整张表怎么对上，改错影响面最大，一律提示重点核对。
      attention: true,
      restore: { kind: "matchKeys", begin: beginKeys, end: endKeys },
    });
    beginKeys = suggestedBegin;
    endKeys = suggestedEnd;
  }

  return {
    beginMapping: mappings.begin,
    endMapping: mappings.end,
    beginKeys,
    endKeys,
    changes: [...collected.values()].filter(
      (change) => change.before !== change.after,
    ),
    // 后续的自动改动可能已经把某条待定建议变成现状，那就不必再问用户
    pending: pending.filter((item) =>
      item.apply.kind === "mapping"
        ? faValueText(mappings[item.apply.side][item.apply.key]) !==
          item.suggested
        : true,
    ),
  };
}

// 补充清单是另一套结构：新增/处置两张表各有自己的字段和匹配键。
export type FaSupplementTarget = "addition" | "disposal";
export const FA_SUPPLEMENT_ROLES: Record<
  string,
  { target: FaSupplementTarget; key: string; label: string }
> = {
  addition_method: { target: "addition", key: "method", label: "新增清单 变动方式" },
  addition_date: { target: "addition", key: "date", label: "新增清单 变动日期" },
  disposal_method: { target: "disposal", key: "method", label: "处置清单 变动方式" },
  disposal_date: { target: "disposal", key: "date", label: "处置清单 变动日期" },
  disposal_orig: { target: "disposal", key: "originalValue", label: "处置清单 原值" },
  disposal_dep: { target: "disposal", key: "depreciation", label: "处置清单 累计折旧" },
};
export type FaSupplementRestore =
  | { kind: "supplement"; target: FaSupplementTarget; key: string; value?: string }
  | { kind: "supplementKeys"; target: FaSupplementTarget; keys: string[] };
export type FaSupplementChange = Omit<FaMappingChange, "restore"> & {
  restore: FaSupplementRestore;
};
export type FaSupplementSideState = Record<
  string,
  string | string[] | boolean | number | undefined
> & {
  keys?: string[];
  matchKeysVerified?: boolean;
};
export type FaSupplementPlanInput = {
  addition: FaSupplementSideState;
  disposal: FaSupplementSideState;
  autoApplied?: FaLlmSuggestionLike[];
  fieldReviews?: FaLlmSuggestionLike[];
  matchReview?: FaMatchReviewLike;
  autoApply?: boolean;
};
export type FaSupplementPlan = {
  addition: FaSupplementSideState;
  disposal: FaSupplementSideState;
  changes: FaSupplementChange[];
  pending: FaPendingSuggestion[];
};

export function planFaSupplementChanges(
  input: FaSupplementPlanInput,
): FaSupplementPlan {
  const sides: Record<FaSupplementTarget, FaSupplementSideState> = {
    addition: { ...input.addition },
    disposal: { ...input.disposal },
  };
  const collected = new Map<string, FaSupplementChange>();
  const record = (
    role: string,
    column: string | undefined,
    item: { confidence?: number; reason?: string },
  ) => {
    if (!isVisibleLlmReviewConfidence(item.confidence)) return;
    const spec = FA_SUPPLEMENT_ROLES[role];
    if (!spec) return;
    const before = sides[spec.target][spec.key];
    if (faValueText(before) === faValueText(column)) return;
    if (column === undefined) delete sides[spec.target][spec.key];
    else sides[spec.target][spec.key] = column;
    const id = `${spec.target}.${spec.key}`;
    const existing = collected.get(id);
    collected.set(id, {
      id,
      label: spec.label,
      before: existing ? existing.before : faValueText(before),
      after: faValueText(column),
      reason: item.reason,
      confidence: item.confidence,
      attention:
        item.confidence !== undefined && item.confidence < FA_LOW_CONFIDENCE,
      restore: existing
        ? existing.restore
        : {
            kind: "supplement",
            target: spec.target,
            key: spec.key,
            value: typeof before === "string" ? before : undefined,
          },
    });
  };

  const pending: FaPendingSuggestion[] = [];
  const consider = (
    role: string,
    column: string | undefined,
    item: { confidence?: number; reason?: string; action?: string; autoClearSafe?: boolean },
  ) => {
    if (!isVisibleLlmReviewConfidence(item.confidence)) return;
    const spec = FA_SUPPLEMENT_ROLES[role];
    if (!spec) return;
    const before = sides[spec.target][spec.key];
    if (faValueText(before) === faValueText(column)) return;
    if (
      input.autoApply !== false &&
      shouldAutoApplyFaField(item)
    ) {
      record(role, column, item);
      return;
    }
    pending.push({
      id: `${spec.target}.${spec.key}`,
      label: spec.label,
      current: faValueText(before),
      suggested: faValueText(column),
      reason: item.reason,
      confidence: item.confidence,
      apply: {
        kind: "supplement",
        target: spec.target,
        key: spec.key,
        value: column,
      },
    });
  };

  for (const item of [
    ...(input.autoApplied ?? []),
    ...(input.fieldReviews ?? []),
  ]) {
    if (item.action === "clear") {
      consider(item.role, undefined, item);
      continue;
    }
    if (item.suggested_column?.trim())
      consider(item.role, item.suggested_column.trim(), item);
    const suggested = normalizeFaSuggestedMapping(item.suggested_mapping);
    // 补充清单按角色前缀归属，不看 file_side
    const column = item.role.startsWith("addition_")
      ? suggested.file1
      : suggested.file2 ?? suggested.file1;
    if (column) consider(item.role, column, item);
  }

  const match = input.matchReview;
  if (match && match.action !== "keep") {
    const pairs: [FaSupplementTarget, string[]][] = [
      ["addition", match.suggested_file1_columns ?? []],
      ["disposal", match.suggested_file2_columns ?? []],
    ];
    for (const [target, suggestedKeys] of pairs) {
      // A three-row value collision against the configured primary-ledger keys
      // is stronger evidence than a language-model header guess.  Keep the
      // deterministic result; a user edit clears this flag and re-opens review.
      if (sides[target].matchKeysVerified === true) continue;
      const current = sides[target].keys ?? [];
      if (!suggestedKeys.length) continue;
      if (faValueText(current) === faValueText(suggestedKeys)) continue;
      if (!isVisibleLlmReviewConfidence(match.confidence)) {
        continue;
      }
      if (!shouldAutoApplyFa(match.confidence)) {
        pending.push({
          id: `${target}.keys`,
          label: target === "addition" ? "新增清单 匹配 ID" : "处置清单 匹配 ID",
          current: faValueText(current),
          suggested: faValueText(suggestedKeys),
          reason: match.reasons?.join("；") || match.suggestion_reason,
          confidence: match.confidence,
          apply: { kind: "supplementKeys", target, keys: suggestedKeys },
        });
        continue;
      }
      collected.set(`${target}.keys`, {
        id: `${target}.keys`,
        label: target === "addition" ? "新增清单 匹配 ID" : "处置清单 匹配 ID",
        before: faValueText(current),
        after: faValueText(suggestedKeys),
        reason:
          match.reasons?.join("；") ||
          match.suggestion_reason ||
          "需要与第一步匹配 ID 保持同一口径",
        confidence: match.confidence,
        attention: true,
        restore: { kind: "supplementKeys", target, keys: current },
      });
      sides[target].keys = suggestedKeys;
    }
  }

  // 同一字段可能同时出现在 autoApplied 与 fieldReviews。已应用项通过 Map
  // 天然去重，低把握项此前直接 push，导致界面把同一条建议显示两遍。
  const uniquePending = new Map<string, FaPendingSuggestion>();
  for (const item of pending) uniquePending.set(item.id, item);

  return {
    addition: sides.addition,
    disposal: sides.disposal,
    changes: [...collected.values()].filter(
      (change) => change.before !== change.after,
    ),
    pending: [...uniquePending.values()].filter((item) =>
      item.apply.kind === "supplement"
        ? faValueText(sides[item.apply.target][item.apply.key]) !==
          item.suggested
        : true,
    ),
  };
}

export function faReviewSummary(applied: number, pending = 0): string {
  const done = applied ? `已自动调整 ${applied} 项，不合适可逐条撤销` : "";
  const ask = pending
    ? `另有 ${pending} 项未自动采纳，请确认是否采纳`
    : "";
  if (done && ask) return `LLM 复核完成：${done}；${ask}。`;
  if (done) return `LLM 复核完成：${done}。`;
  if (ask) return `LLM 复核完成：${ask}。`;
  return "LLM 复核完成：现有映射与 LLM 判断一致，未做改动。";
}

export function faReviewDisplayMessage(
  review: { enabled?: boolean; failed?: boolean; message?: string },
  applied: number,
  pending = 0,
): string {
  const original = review.message?.trim() ?? "";
  if (review.failed || !review.enabled || original.includes("跳过本次 LLM")) {
    return (
      original ||
      (review.enabled
        ? "LLM 复核失败。"
        : "LLM 未启用，已保留当前自动映射。")
    );
  }
  // 卫生校验拒绝了建议时，不能把“保留原映射”说成“与 LLM 判断一致”。
  if (original.includes("已忽略")) {
    return applied || pending
      ? `${faReviewSummary(applied, pending)} ${original}`
      : original;
  }
  return faReviewSummary(applied, pending);
}

export function faReviewNarrative(
  message: string | undefined,
  applied: number,
  pending = 0,
): string {
  // The backend's success message contains the useful no-change conclusion
  // (for example that both the field mapping and match keys were checked).
  // Once there are concrete changes, the UI can be more useful by stating how
  // many were applied and how many still need a decision.
  if (applied || pending) return faReviewSummary(applied, pending);
  const text = message?.trim() ?? "";
  // Some providers return fieldReviews with action=keep. Rust therefore used
  // the generic completion message even though the plan correctly produced no
  // net change. Do not leave the user with only "completed" in that case.
  if (/^(?:补充清单\s*)?LLM\s*(?:映射\s*)?复核完成[。.]*$/.test(text)) {
    return faReviewSummary(0);
  }
  return text || faReviewSummary(0);
}

export function faReviewReasons(
  autoApplied: readonly { reason?: string }[] = [],
  fieldReviews: readonly { reason?: string }[] = [],
  matchReasons: readonly string[] = [],
): string[] {
  return [
    ...autoApplied.map((item) => item.reason),
    ...fieldReviews.map((item) => item.reason),
    ...matchReasons,
  ].reduce<string[]>((result, reason) => {
    const text = reason?.trim();
    if (text && !result.includes(text)) result.push(text);
    return result;
  }, []);
}
