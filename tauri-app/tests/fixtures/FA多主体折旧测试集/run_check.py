#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""「FA 多主体折旧测试集」自动核对。

做法：用程序自身的后台任务入口（--rust-table-worker）把每个场景真实跑一遍——
独立「折旧政策对比」工具和 FA List 套表两个入口各跑一次——再逐项对照
「标准答案.json」里手算的预期结果。

用法（在本目录执行）：

    python run_check.py                  # 自动使用 src-tauri/target/debug/audit-toolbox.exe
    python run_check.py --exe 程序路径    # 指定要核对的可执行程序
    python run_check.py --only 综合      # 只跑名称含该关键字的场景

前提：先用当前代码构建调试版，否则核对的是旧程序：

    cargo build --manifest-path src-tauri/Cargo.toml --bin audit-toolbox

导出的 Excel 和「核对报告.txt」默认放在本目录「输出_自动核对」下，可直接打开查看。
"""

import argparse
import datetime
import json
import os
import shutil
import subprocess
import sys

import openpyxl

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.normpath(os.path.join(HERE, os.pardir, os.pardir, os.pardir))
DEFAULT_EXE = os.path.join(ROOT, "src-tauri", "target", "debug", "audit-toolbox.exe")
COMPANY_SHEET = "分主体折旧政策对比"
COMPANY_FIRST_SHEETS = ["FA List", "≤12月卡片明细", "新增清单_BKD", "处置清单_BKD", "疑似费用化"]
FA_LIST_BASE = ["公司 ID", "资产类别", "固定资产编号", "固定资产名称", "入账开始日期", "使用寿命(月)",
                "残值率", "原值", "累计折旧", "本年折旧", "净值", "已提足折旧", "提足折旧时间"]
RATE_TOL, MONEY_TOL = 0.000001, 0.005
LETTERS = "ABCDEFGHIJKLMNOPQRSTUVWXYZ"

LINES = []
COUNTS = {"通过": 0, "失败": 0, "观察": 0}


def emit(line=""):
    LINES.append(line)
    try:
        print(line)
    except UnicodeEncodeError:
        print(line.encode("gbk", "replace").decode("gbk"))


def check(ok, title, expected, actual):
    COUNTS["通过" if ok else "失败"] += 1
    emit("[{}] {}  期望：{}  实际：{}".format("通过" if ok else "失败", title, expected, actual))


def observe(title, actual):
    COUNTS["观察"] += 1
    emit("[观察] {}：{}".format(title, actual))


def text(value):
    return "" if value is None else str(value)


def num(value):
    return 0.0 if value in (None, "") else float(value)


# ---------------------------------------------------------------- 运行程序
def run_job(exe, method, params, work, job_id):
    """走程序自身的后台任务入口执行一个任务，返回任务结果。"""
    request = {
        "jobId": job_id, "method": method, "params": params,
        "cancelPath": os.path.join(work, "cancel.flag"),
        "pausePath": os.path.join(work, "pause.flag"),
        "memoryProtected": False,
    }
    proc = subprocess.run([exe, "--rust-table-worker"],
                          input=json.dumps(request, ensure_ascii=False) + chr(10),
                          capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=900)
    final = None
    for line in proc.stdout.splitlines():
        if not line.startswith("{"):
            continue
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if event.get("phase") in ("completed", "failed", "cancelled"):
            final = event
    if final is None:
        raise RuntimeError("程序没有返回结果。" + proc.stderr[-600:])
    if final["phase"] != "completed":
        raise RuntimeError(method + " 未成功：" + json.dumps(final.get("result"), ensure_ascii=False)[:900])
    return final.get("result") or {}


class Run:
    """一次完整的界面操作：上传两期清单 → 选匹配键和映射 → 导出。"""

    def __init__(self, name, scene, company_headers, keys="card", company="both", llm=False, force_disk=False,
                 disposal_companies=None):
        self.name, self.scene, self.company_headers = name, scene, company_headers
        self.keys, self.company, self.llm, self.force_disk = keys, company, llm, force_disk
        self.disposal_companies = disposal_companies or []
        self.policy = self.fa_list = ""
        self.export_message = ""
        self.match_stats = {}

    def mapping(self, side):
        """返回 (匹配键, 字段映射)。side 为 begin / end。"""
        header = self.company_headers[0 if side == "begin" else 1]
        mapped = self.company == "both" or self.company == side
        mapping = {"category": "资产类别", "name": "资产名称", "startDate": "入账日期", "life": "使用寿命(月)",
                   "residualRate": "残值率", "originalValue": "原值", "depreciation": "累计折旧"}
        if side == "end":
            mapping["currentYearDep"] = "本年折旧"
        keys = ["卡片编号"]
        if mapped:
            mapping["companyId"] = header
            if self.keys == "company":
                keys.append(header)
        return keys, mapping

    def params(self, output):
        begin_keys, begin_mapping = self.mapping("begin")
        end_keys, end_mapping = self.mapping("end")
        params = {
            "beginPath": os.path.join(HERE, self.scene, "期初清单.xlsx"),
            "endPath": os.path.join(HERE, self.scene, "期末清单.xlsx"),
            "beginHeaderRow": 1, "endHeaderRow": 1,
            "beginKeys": begin_keys, "endKeys": end_keys,
            "beginMapping": begin_mapping, "endMapping": end_mapping,
            "beginDisplayName": "期初清单", "endDisplayName": "期末清单",
            "outputPath": output,
            "__settings": {"llm": {"enabled": self.llm}},
        }
        if self.llm:
            # 用内置替身代替真实模型：只验证版式与取数，不联网
            params["__llmAnalysisMock"] = {"title": "模拟 LLM 分析"}
            params["__policyTaxLlmMock"] = {"items": []}
        if self.force_disk:
            params["__forceDisk"] = True
        return params

    def execute(self, exe, out):
        self.policy = os.path.join(out, self.name + "_折旧政策对比.xlsx")
        self.fa_list = os.path.join(out, self.name + "_FA_List套表.xlsx")
        run_job(exe, "fa.policy_export", self.params(self.policy), out, self.name + "-policy")
        params = self.params(self.fa_list)
        params.update({"balanceSheetDate": "2025-12-31", "beginOriginalValue": "原值", "endOriginalValue": "原值",
                       "beginDepreciation": "累计折旧", "endDepreciation": "累计折旧", "endResidualRate": "残值率"})
        result = run_job(exe, "fa.match", params, out, self.name + "-match")
        self.match_stats = result.get("stats") or {}
        result = run_job(exe, "fa.export", params, out, self.name + "-export")
        self.export_message = text(result.get("exportMessage"))


# ---------------------------------------------------------------- 读取导出表
def load(path, data_only=False):
    return openpyxl.load_workbook(path, data_only=data_only)


def table(wb, name, labelled=True):
    """返回 (表头, 数据行, 工作表)。版式：第 1 行表头、第 2 行来源标注、第 3 行起为数据；套表地图没有标注行。"""
    ws = wb[name]
    rows = [list(r) for r in ws.iter_rows(values_only=True)]
    head = next(i for i, r in enumerate(rows) if r and r[0] not in (None, ""))
    headers = list(rows[head])
    while headers and headers[-1] is None:
        headers.pop()
    data = []
    for r in rows[head + (2 if labelled else 1):]:
        if not r or r[0] == "本表说明" or all(c in (None, "") for c in r):
            break
        data.append((list(r) + [None] * len(headers))[:len(headers)])
    return headers, data, ws


def policy_rows(headers, data):
    """政策页数据行 → [(主体或空, [期初类别, 期末类别, 期初寿命, 期末寿命, 期初残值率, 期末残值率, 期初原值, 期末原值, 判断, 影响])]。"""
    by_company = headers[0] == "主体"
    out = []
    for r in data:
        c = r if by_company else [None] + r
        out.append((text(c[0]), [text(c[1]), text(c[2]), num(c[3]), num(c[4]), num(c[5]), num(c[6]),
                                 num(c[7]), num(c[8]), text(c[9]), num(c[10])]))
    return out


def key_of(subject, values):
    return (text(subject), text(values[0]), text(values[1]), int(round(values[2])), int(round(values[3])))


def split(expected):
    """标准答案的一行 → (主体, 10 个值)。11 项为分主体行，10 项为整体行。"""
    return (text(expected[0]), expected[1:]) if len(expected) == 11 else ("", expected)


def compare(expected, actual):
    """返回不符说明；空串表示一致。"""
    subject, values = actual
    want_subject, want = split(expected)
    if text(subject) != want_subject:
        return "主体应为{}，实际{}".format(want_subject, subject)
    for index, item in enumerate(want):
        tolerance = RATE_TOL if index in (4, 5) else MONEY_TOL
        same = text(values[index]) == item if isinstance(item, str) else abs(values[index] - item) <= tolerance
        if not same:
            return "第{}列应为{}，实际{}".format(index + 2, item, values[index])
    return ""


def plain(rows):
    """标准答案行统一成可比较的 [文本或浮点] 列表。"""
    return [[c if isinstance(c, str) else float(c) for c in row] for row in rows]


def check_policy_sheet(path, sheet, expected_rows, title):
    wb = load(path)
    if sheet not in wb.sheetnames:
        check(False, title, "有这一页", "没有这一页：" + str(wb.sheetnames))
        return
    headers, data, _ = table(wb, sheet)
    rows = policy_rows(headers, data)
    actual = {key_of(*row): row for row in rows}
    issues = []
    for expected in expected_rows:
        subject, values = split(expected)
        row = actual.get(key_of(subject, values))
        issue = compare(expected, row) if row else "找不到这一行"
        if issue:
            issues.append("[{}] {}".format("/".join(text(v) for v in expected[:3]), issue))
    extra = len(rows) - len(expected_rows)
    check(not issues and extra == 0, title, "{} 行与标准答案一致".format(len(expected_rows)),
          "共 {} 行；{}".format(len(rows), "；".join(issues[:3]) if issues else ("多出 {} 行".format(extra) if extra > 0 else "全部一致")))


def check_rows_contain(path, sheet, expected_rows, title, description):
    wb = load(path)
    headers, data, _ = table(wb, sheet)
    actual = {key_of(*row): row for row in policy_rows(headers, data)}
    issues = []
    for expected in expected_rows:
        subject, values = split(expected)
        row = actual.get(key_of(subject, values))
        issue = compare(expected, row) if row else "找不到这一行"
        if issue:
            issues.append("[{}] {}".format("/".join(text(v) for v in expected[:3]), issue))
    check(not issues, title, description, "全部出现" if not issues else "；".join(issues[:3]))


# ---------------------------------------------------------------- 各类核对
def check_standalone(run, ans):
    """独立「折旧政策对比」工具的产出。"""
    names = load(run.policy).sheetnames
    if "政策行_分主体" in ans:
        check(names == ["折旧政策对比", COMPANY_SHEET, "税法最低折旧年限参考"],
              run.name + "｜独立工具页签顺序", "整体对比 → 分主体对比 → 税法参考", names)
        check_policy_sheet(run.policy, COMPANY_SHEET, ans["政策行_分主体"], run.name + "｜独立工具·分主体页")
    elif not ans.get("仅观察"):
        check(names == ["折旧政策对比", "税法最低折旧年限参考"],
              run.name + "｜独立工具页签", "只有整体对比和税法参考两页", names)
    overall_key = overall_answer_key(run, ans)
    if overall_key:
        check_policy_sheet(run.policy, "折旧政策对比", ans[overall_key], run.name + "｜独立工具·整体页")


def overall_answer_key(run, ans):
    """整体页该用哪份标准答案：组合键匹配用组合键答案，其余用普通答案；单键匹配的出错场景只查误报行。"""
    if "政策行_整体" in ans:
        return "政策行_整体"
    return "政策行_整体_组合键" if run.keys == "company" and "政策行_整体_组合键" in ans else None


def check_fa_workbook(run, ans):
    """FA List 套表的产出。"""
    wb = load(run.fa_list)
    values = load(run.fa_list, data_only=True)
    names = wb.sheetnames
    has_company = COMPANY_SHEET in names
    if has_company:
        check(names.index(COMPANY_SHEET) == names.index("折旧期间") + 1,
              run.name + "｜分主体页位置", "紧跟「折旧期间」之后", names)
    if "仅观察" not in ans:
        check(names.index("疑似费用化") == names.index("≤12月卡片明细") + 1,
              run.name + "｜疑似费用化页位置", "紧跟「≤12月卡片明细」之后", names)
    _, map_rows, _ = table(wb, "01_套表地图", labelled=False)
    mapped = [text(r[0]) for r in map_rows]
    check(mapped == [n for n in names if n != "01_套表地图"], run.name + "｜套表地图", "与实际页签一一对应", mapped)

    # 两个入口的政策页必须一致
    if "政策行_分主体" in ans:
        check_policy_sheet(run.fa_list, COMPANY_SHEET, ans["政策行_分主体"], run.name + "｜FA List·分主体页")
    overall_key = overall_answer_key(run, ans)
    if overall_key:
        check_policy_sheet(run.fa_list, "折旧期间", ans[overall_key], run.name + "｜FA List·折旧期间(整体页)")
    single_only = run.keys == "card" and "整体_单键误报行" in ans
    if single_only:
        check_rows_contain(run.fa_list, "折旧期间", ans["整体_单键误报行"], run.name + "｜只用卡片编号匹配时整体页出现假变动",
                           "出现 {} 行跨公司错配".format(len(ans["整体_单键误报行"])))
        check_rows_contain(run.policy, "折旧政策对比", ans["整体_单键误报行"], run.name + "｜独立工具整体页同样出现假变动",
                           "出现 {} 行".format(len(ans["整体_单键误报行"])))

    # 五张清单首列
    for sheet in COMPANY_FIRST_SHEETS:
        headers, data, _ = table(wb, sheet)
        check(headers[0] == "公司 ID", run.name + "｜" + sheet + " 首列", "公司 ID", headers[0])
        if sheet in ("新增清单_BKD", "处置清单_BKD"):
            observe(run.name + "｜" + sheet + " 列头", headers)

    fa_headers, fa_data, fa_ws = table(wb, "FA List")
    check(fa_headers[:13] == FA_LIST_BASE and fa_headers[13] is None and fa_headers[14] == "月折旧额",
          run.name + "｜FA List 列式", "13 个基础列 + 空一列 + 折旧测算公式区", fa_headers[:16])
    check(len(fa_data) == ans.get("FA_List", {}).get("笔数", len(fa_data)), run.name + "｜FA List 笔数",
          ans.get("FA_List", {}).get("笔数", "不限"), len(fa_data))

    # 插列后公式引用跟着右移
    col = {name: index + 1 for index, name in enumerate(fa_headers)}
    source = {name: LETTERS[col[name] - 1] for name in ("原值", "残值率", "使用寿命(月)", "累计折旧", "本年折旧")}
    formula = text(fa_ws.cell(row=3, column=col["月折旧额"]).value)
    wanted = '=IFERROR(ROUND({原值}3*(1-IF({残值率}3="",0,IF({残值率}3>1,{残值率}3/100,{残值率}3)))/{使用寿命(月)}3,2),0)'.format(**source)
    check(formula == wanted, run.name + "｜FA List 月折旧额公式引用", wanted, formula)
    check(text(fa_ws.cell(row=3, column=col["账面本年折旧"]).value) == "={0}3".format(source["本年折旧"]),
          run.name + "｜FA List 账面本年折旧公式引用", "指向本年折旧列", text(fa_ws.cell(row=3, column=col["账面本年折旧"]).value))
    check(text(fa_ws.cell(row=3, column=col["差异_累计折旧"]).value) == "={0}3-{1}3".format(source["累计折旧"], LETTERS[col["测算的累计折旧"] - 1]),
          run.name + "｜FA List 差异_累计折旧公式引用", "累计折旧 − 测算的累计折旧", text(fa_ws.cell(row=3, column=col["差异_累计折旧"]).value))

    # 公司 ID 保持文本、保留前导零
    bad = []
    for sheet in COMPANY_FIRST_SHEETS:
        _, data, _ = table(wb, sheet)
        bad += ["{} 第{}行".format(sheet, index + 3) for index, r in enumerate(data)
                if text(r[2]) and r[0] not in (None, "") and not isinstance(r[0], str)]
    check(not bad, run.name + "｜公司 ID 为文本", "全部是文本", "全部是文本" if not bad else bad[:4])

    # 疑似费用化
    exp = ans.get("疑似费用化")
    if exp is not None:
        headers, data, _ = table(wb, "疑似费用化")
        check(headers[-1] == "疑似原因" and headers[:13] == FA_LIST_BASE, run.name + "｜疑似费用化列式",
              "FA List 的 13 列 + 疑似原因", headers)
        got = [[text(r[0]), text(r[2]), text(r[3]), num(r[7]), text(r[13])] for r in data]
        want = plain(exp.get("行", []))
        total = sum(r[3] for r in got)
        check(len(got) == exp["笔数"] and sorted(got) == sorted(want), run.name + "｜疑似费用化明细",
              "笔数 {}，逐行一致".format(exp["笔数"]),
              "笔数 {}".format(len(got)) + ("" if sorted(got) == sorted(want) else "；实际前 3 行：{}".format(got[:3])))
        check(abs(total - exp.get("原值合计", total)) < MONEY_TOL, run.name + "｜疑似费用化原值合计",
              exp.get("原值合计", "不限"), total)
        leaked = [c for c in exp.get("不应出现", []) if any(r[1] == c for r in got)]
        check(not leaked, run.name + "｜已处置、已改名、小写关键词的卡片不进疑似费用化", "都不出现",
              "都不出现" if not leaked else "出现了 {}".format(leaked))
        fa_keys = {(text(r[0]), text(r[2])) for r in fa_data}
        check(all((r[0], r[1]) in fa_keys for r in got), run.name + "｜疑似费用化卡片都能在 FA List 回查到",
              "全部能回查", "全部能回查")
        if "LLM分析" in names:
            cells = [c for row in wb["LLM分析"].iter_rows(values_only=True) for c in row if isinstance(c, str)]
            sentence = next((c for c in cells if "命中费用化关键词" in c), "")
            check("{} 张卡片".format(len(got)) in sentence and "{:,.2f}".format(total) in sentence,
                  run.name + "｜LLM分析页的笔数与金额取全量", "{} 张卡片 / {:,.2f} 元".format(len(got), total), sentence[:90])

    if "12月以内卡片" in ans:
        _, data, _ = table(wb, "≤12月卡片明细")
        got = [text(r[2]) for r in data if r[1] not in (None, "")]
        check(got == ans["12月以内卡片"], run.name + "｜≤12月卡片明细", ans["12月以内卡片"], got)

    # 新增 / 处置清单
    _, addition, _ = table(wb, "新增清单_BKD")
    _, disposal, _ = table(wb, "处置清单_BKD")
    added = [[text(r[0]), text(r[2]), text(r[7]), num(r[8])] for r in addition]
    disposed = [[text(r[0]), text(r[2]), text(r[11]), num(r[7])] for r in disposal]
    if run.keys == "company" and "新增清单_组合键" in ans:
        exp = ans["新增清单_组合键"]
        listed = all(w in added for w in plain(exp["行"]))
        check(len(added) == exp["笔数"] and listed, run.name + "｜新增清单",
              "笔数 {}，关键行一致".format(exp["笔数"]), "笔数 {}，{}".format(len(added), "关键行一致" if listed else "实际：{}".format(added[:6])))
        check(abs(sum(r[3] for r in added) - exp["原值增加合计"]) < MONEY_TOL, run.name + "｜新增清单原值增加合计",
              exp["原值增加合计"], sum(r[3] for r in added))
    if single_only and "新增清单_单键误报行" in ans:
        check(all(any(g == w for g in added) for w in plain(ans["新增清单_单键误报行"])),
              run.name + "｜只用卡片编号匹配时新增清单出现假的原值调增", "出现 2 行", added[:4])
    if run.keys == "company" and "处置清单_组合键" in ans:
        exp = ans["处置清单_组合键"]
        listed = all(w in disposed for w in plain(exp["行"]))
        check(len(disposed) == exp["笔数"] and listed, run.name + "｜处置清单",
              "笔数 {}，关键行一致".format(exp["笔数"]), "笔数 {}，{}".format(len(disposed), "关键行一致" if listed else "实际：{}".format(disposed)))
        check(abs(sum(r[3] for r in disposed) - exp["原值减少合计"]) < MONEY_TOL, run.name + "｜处置清单原值减少合计",
              exp["原值减少合计"], sum(r[3] for r in disposed))
    if single_only and "处置清单_单键" in ans:
        exp = ans["处置清单_单键"]
        leaked = [r for r in disposed if r[1] in exp["不应出现"]]
        check(len(disposed) == exp["笔数"] and not leaked and all(any(g == w for g in disposed) for w in plain(exp["误报行"])),
              run.name + "｜只用卡片编号匹配时处置清单漏掉 1001、多出假的 1002", "笔数 {}，不含 1001".format(exp["笔数"]),
              "笔数 {}".format(len(disposed)) + ("" if not leaked else "；含 {}".format(leaked)))

    # 处置清单公式：插列后列位由 H/O 变为 I/P
    headers, data, ws = table(wb, "处置清单_BKD")
    col = {name: index + 1 for index, name in enumerate(headers)}
    ws_values = values["处置清单_BKD"]
    formula_ok, cache_ok, sample = True, True, ""
    for index in range(len(data)):
        row = index + 3
        current = text(ws.cell(row=row, column=col["本年折旧"]).value)
        dep = text(ws.cell(row=row, column=col["处置折旧"]).value)
        if current != "=P{0}-I{0}".format(row) or dep != "=I{0}".format(row):
            formula_ok, sample = False, sample or "{0} / {1}".format(current, dep)
        opening = num(ws_values.cell(row=row, column=col["年初累计折旧"]).value)
        current_value = num(ws_values.cell(row=row, column=col["本年折旧"]).value)
        dep_value = num(ws_values.cell(row=row, column=col["处置折旧"]).value)
        if abs(dep_value - opening) > MONEY_TOL or abs(current_value - (dep_value - opening)) > MONEY_TOL:
            cache_ok = False
    check(formula_ok, run.name + "｜处置清单公式引用", "本年折旧 =P行-I行，处置折旧 =I行", sample or "全部正确")
    check(cache_ok, run.name + "｜处置清单公式保存的数值", "处置折旧＝年初累计折旧，本年折旧＝二者之差", "一致" if cache_ok else "不一致")

    # 分主体页形态
    if has_company:
        _, company, ws_company = table(wb, COMPANY_SHEET)
        subjects = [text(r[0]) for r in company]
        contiguous = len(set(subjects)) == len([s for i, s in enumerate(subjects) if i == 0 or subjects[i - 1] != s])
        check(all(subjects) and contiguous, run.name + "｜分主体页按主体连续排列、主体不留空", "同一主体的行连在一起", subjects)
        check(ws_company.auto_filter.ref is not None, run.name + "｜分主体页可筛选", "已开筛选", ws_company.auto_filter.ref)
        if "仅观察" not in ans:
            _, overall, _ = table(wb, "折旧期间")
            company_end = sum(num(r[8]) for r in company)
            company_begin = sum(num(r[7]) for r in company)
            overall_end = sum(num(r[7]) for r in overall)
            overall_begin = sum(num(r[6]) for r in overall)
            check(abs(company_end - overall_end) < MONEY_TOL and abs(company_begin - overall_begin) < MONEY_TOL,
                  run.name + "｜分主体页与整体页的原值合计相等",
                  "期初 {} / 期末 {}".format(int(overall_begin), int(overall_end)),
                  "期初 {} / 期末 {}".format(int(company_begin), int(company_end)))

    if "FA_List公司ID" in ans:
        exp = ans["FA_List公司ID"]
        got = {text(r[2]): text(r[0]) for r in fa_data}
        check(all(got.get(k) == v for k, v in exp.items()), run.name + "｜FA List 公司 ID 取值", exp, got)


def check_no_company(run, expect_disposal_companies):
    """不应生成分主体页的场合：公司 ID 列要么全空，要么只有一侧有值。"""
    for label, path in (("独立工具", run.policy), ("FA List", run.fa_list)):
        names = load(path).sheetnames
        check(COMPANY_SHEET not in names, run.name + "｜" + label + "不应有分主体页", "没有这一页",
              "没有这一页" if COMPANY_SHEET not in names else names)
    wb = load(run.fa_list)
    blank = {}
    for sheet in COMPANY_FIRST_SHEETS:
        _, data, _ = table(wb, sheet)
        blank[sheet] = all(r[0] in (None, "") for r in data if text(r[2]))
    expect = {sheet: sheet not in expect_disposal_companies for sheet in COMPANY_FIRST_SHEETS}
    check(blank == expect, run.name + "｜各清单公司 ID 是否留空",
          "留空：{}".format([s for s in expect if expect[s]]), "留空：{}".format([s for s in blank if blank[s]]))
    for sheet in expect_disposal_companies:
        _, data, _ = table(wb, sheet)
        got = sorted({text(r[0]) for r in data if text(r[2])})
        check(bool(got) and set(got) <= set(expect_disposal_companies[sheet]) | {""}, run.name + "｜" + sheet + " 公司 ID 取值",
              sorted(expect_disposal_companies[sheet]), got)


def observe_mismatch(run):
    """两期公司标识类型不一致：只记录实际表现，不做判定。"""
    wb = load(run.policy)
    names = wb.sheetnames
    observe(run.name + "｜独立工具页签", names)
    observe(run.name + "｜导出完成提示", run.export_message.split("===CORRECTION_WARNINGS===")[0].split("（")[0])
    if COMPANY_SHEET in names:
        _, data, _ = table(wb, COMPANY_SHEET)
        for subject, v in policy_rows(*table(wb, COMPANY_SHEET)[:2]):
            observe(run.name + "｜分主体页", "主体 {}：{} → {}，期初原值 {} → 期末原值 {}，{}".format(
                subject, v[0], v[1], v[6], v[7], v[8]))
        _, data, _ = table(wb, "折旧政策对比")
        for subject, v in policy_rows(*table(wb, "折旧政策对比")[:2]):
            observe(run.name + "｜整体页", "{} → {}，期初原值 {} → 期末原值 {}，{}".format(v[0], v[1], v[6], v[7], v[8]))
    wb = load(run.fa_list)
    observe(run.name + "｜FA List 套表页签", wb.sheetnames)


def same_sheet(path_a, path_b, sheet_a, sheet_b, title):
    a = table(load(path_a), sheet_a)[1] if sheet_a in load(path_a).sheetnames else None
    b = table(load(path_b), sheet_b)[1] if sheet_b in load(path_b).sheetnames else None
    check(a is not None and a == b, title, "两次结果逐格相同", "相同" if a == b else "不同")


def main():
    parser = argparse.ArgumentParser(description="FA 多主体折旧测试集自动核对")
    parser.add_argument("--exe", default=DEFAULT_EXE, help="要核对的可执行程序")
    parser.add_argument("--only", default="", help="只跑名称含该关键字的场景")
    parser.add_argument("--out", default=os.path.join(HERE, "输出_自动核对"), help="导出 Excel 的存放目录")
    args = parser.parse_args()
    if not os.path.isfile(args.exe):
        sys.exit("找不到程序：{}。请先用当前代码构建：cargo build --manifest-path src-tauri/Cargo.toml --bin audit-toolbox".format(args.exe))
    src = os.path.join(ROOT, "src-tauri", "src")
    newest = max([os.path.getmtime(os.path.join(base, f)) for base, _, files in os.walk(src) for f in files if f.endswith(".rs")] or [0])
    stamp = lambda t: datetime.datetime.fromtimestamp(t).strftime("%Y-%m-%d %H:%M")
    emit("核对时间：{}".format(datetime.datetime.now().strftime("%Y-%m-%d %H:%M:%S")))
    emit("被核对程序：{}（构建于 {}）".format(args.exe, stamp(os.path.getmtime(args.exe))))
    emit("源码最后修改：{}".format(stamp(newest)))
    if os.path.getmtime(args.exe) < newest:
        emit("注意：程序比源码旧，核对结果可能不代表当前代码，建议重新构建后再跑。")
    emit()
    with open(os.path.join(HERE, "标准答案.json"), encoding="utf-8") as handle:
        answers = json.load(handle)["场景"]
    pair = ("公司代码", "公司编码")
    runs = [
        Run("综合-只用卡片编号匹配", "00_综合场景", pair, keys="card"),
        Run("综合-卡片编号加公司代码匹配", "00_综合场景", pair, keys="company"),
        Run("综合-组合键-大数据方式", "00_综合场景", pair, keys="company", force_disk=True),
        Run("综合-组合键-开启大模型", "00_综合场景", pair, keys="company", llm=True),
        Run("综合-公司ID未映射", "00_综合场景", pair, keys="card", company="none"),
        Run("综合-仅期初映射公司ID", "00_综合场景", pair, keys="card", company="begin",
            disposal_companies=["0010", "0020", "0040"]),
        Run("对冲变动", "01_对冲变动", pair),
        Run("单主体", "02_单主体", pair),
        Run("标识类型不一致-两期都映射", "03_两期标识类型不一致", ("公司代码", "公司名称")),
        Run("标识类型不一致-仅期初映射", "03_两期标识类型不一致", ("公司代码", "公司名称"), company="begin",
            disposal_companies=["0010", "0020"]),
        Run("所属公司-手工映射", "04_公司列叫所属公司", ("所属公司", "所属公司")),
    ]
    if os.path.isdir(args.out):
        shutil.rmtree(args.out)
    os.makedirs(args.out)
    emit("一、逐场景执行并核对")
    for run in runs:
        if args.only and args.only not in run.name:
            continue
        run.execute(args.exe, args.out)
        emit("")
        emit("◆ {}（匹配键：{}；公司 ID：{}）".format(
            run.name, "卡片编号" if run.keys == "card" else "卡片编号 + 公司列",
            {"both": "两期都映射", "begin": "仅期初映射", "end": "仅期末映射", "none": "未映射"}[run.company]))
        stats = run.match_stats
        observe("匹配统计", "共 {rows} 行，两期都有 {both}，仅期初 {beginOnly}，仅期末 {endOnly}，重复键 {dup} 组".format(
            rows=stats.get("rows"), both=stats.get("both"), beginOnly=stats.get("beginOnly"),
            endOnly=stats.get("endOnly"), dup=(stats.get("duplicates") or {}).get("duplicateValueCount")))
        ans = answers[run.scene]
        if run.company == "none":
            check_no_company(run, {})
        elif run.company == "begin":
            # 只有期初映射了公司 ID：处置清单取期初、应当有值；其余清单取期末、应当留空
            check_no_company(run, {"处置清单_BKD": run.disposal_companies})
        elif ans.get("仅观察"):
            observe_mismatch(run)
        else:
            check_standalone(run, ans)
            check_fa_workbook(run, ans)

    emit("")
    emit("二、跨场景一致性")
    by_name = {run.name: run for run in runs}
    single, combo, disk, llm = (by_name.get(n) for n in (
        "综合-只用卡片编号匹配", "综合-卡片编号加公司代码匹配", "综合-组合键-大数据方式", "综合-组合键-开启大模型"))
    done = [run for run in runs if run.fa_list]
    single, combo, disk, llm = (by_name.get(n) for n in (
        "综合-只用卡片编号匹配", "综合-卡片编号加公司代码匹配", "综合-组合键-大数据方式", "综合-组合键-开启大模型"))
    single, combo, disk, llm = (r if r in done else None for r in (single, combo, disk, llm))
    if single and combo:
        same_sheet(single.fa_list, combo.fa_list, COMPANY_SHEET, COMPANY_SHEET, "分主体页不因匹配键选择而变化（单键 vs 组合键）")
        same_sheet(single.policy, combo.policy, COMPANY_SHEET, COMPANY_SHEET, "独立工具分主体页不因匹配键选择而变化")
    if combo and disk:
        for sheet in (COMPANY_SHEET, "折旧期间"):
            same_sheet(combo.fa_list, disk.fa_list, sheet, sheet, "大数据方式与普通方式结果一致：" + sheet)
    if combo and llm:
        for sheet in (COMPANY_SHEET, "折旧期间"):
            same_sheet(combo.fa_list, llm.fa_list, sheet, sheet, "开启大模型不影响确定性结果：" + sheet)
        check("LLM分析" in load(llm.fa_list).sheetnames, "开启大模型时有 LLM分析页", "有", load(llm.fa_list).sheetnames)

    emit("")
    emit("三、汇总：通过 {通过} 项，失败 {失败} 项，观察 {观察} 项".format(**COUNTS))
    with open(os.path.join(args.out, "核对报告.txt"), "w", encoding="utf-8") as handle:
        handle.write(chr(10).join(LINES) + chr(10))
    emit("导出的 Excel 与核对报告见：{}".format(args.out))
    sys.exit(1 if COUNTS["失败"] else 0)


if __name__ == "__main__":
    main()
