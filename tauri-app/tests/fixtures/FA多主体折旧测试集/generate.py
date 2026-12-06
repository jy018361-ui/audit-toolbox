#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""生成「FA 多主体折旧测试集」的全部输入清单（公司与卡片均为虚构）。

用法（在本目录执行）：

    python generate.py

每个场景一个子目录，各含「期初清单.xlsx」「期末清单.xlsx」，表头均在第 1 行，
工作表名统一为「固定资产清单」。期初口径 2024-12-31，期末口径 2025-12-31。

场景一览（预期结果见 README.md 与 标准答案.json）：

    00_综合场景              四家公司 + 未填公司的卡片，覆盖本测试集全部检查点
    01_对冲变动              两家公司残值率反向变动、原值相等——整体汇总显示「一致」
    02_单主体                只有一家公司——不应生成分主体页
    03_两期标识类型不一致     期初只有公司代码、期末只有公司名称
    04_公司列叫所属公司        公司列表头不在自动识别词表内（界面手工检查用）

字段含义（卡片定义里的简写）：

    code   公司代码（文本，保留前导零；"" 表示留空）
    life   使用寿命(月)      res  残值率（小数）      orig  原值
    o / c  期初 / 期末；只在某一期出现的卡片另一期全部留空
"""

import os

from openpyxl import Workbook
from openpyxl.styles import Alignment, Font, PatternFill
from openpyxl.utils import get_column_letter

BASE_HEADERS = [
    "卡片编号", "资产类别", "资产名称", "入账日期",
    "使用寿命(月)", "残值率", "原值", "累计折旧", "本年折旧",
]
COMPANY_NAMES = {"0010": "甲公司", "0020": "乙公司", "0030": "丙公司", "0040": "丁公司"}


class Card:
    """一张卡片在两期的全部属性；期为 None 表示该期不在册。"""

    unset = "未指定"

    def __init__(self, card, code, category, name, start, life=None, res=None, orig=None,
                 code_open=None, code_close=None, category_close=None, name_close=None,
                 life_close=unset, res_close=unset, orig_close=unset):
        self.card = card
        self.code_open = code if code_open is None else code_open
        # 只在一期出现的卡片，另一期的公司代码默认与本期一致；"" 表示有意留空
        self.code_close = code if code_close is None else code_close
        self.start = start
        self.cat_open = category
        self.cat_close = category if category_close is None else category_close
        self.name_open = name
        self.name_close = name if name_close is None else name_close
        self.life_open, self.res_open, self.orig_open = life, res, orig
        # 未指定期末值时沿用期初值；显式传 None 表示期末不在册
        self.life_close = life if life_close is self.unset else life_close
        self.res_close = res if res_close is self.unset else res_close
        self.orig_close = orig if orig_close is self.unset else orig_close

    @property
    def in_open(self):
        return self.orig_open is not None

    @property
    def in_close(self):
        return self.orig_close is not None

    @staticmethod
    def _dep(orig, life, res, months):
        monthly = orig * (1 - res) / life
        return round(monthly, 2) * months

    def depreciation(self):
        """返回 (期初累计折旧, 期末累计折旧, 期末本年折旧)，只为让清单看起来像真数据。"""
        year = 2025
        months_this_year = 12 - int(self.start[5:7]) if self.start[:4] == str(year) else 12
        if self.in_open:
            dep_open = round(self.orig_open * 0.40, 2)
        else:
            dep_open = None
        if self.in_close:
            current = round(self._dep(self.orig_close, self.life_close, self.res_close, months_this_year), 2)
            dep_close = round((dep_open or 0) + current, 2)
        else:
            current, dep_close = 0, None
        return dep_open, dep_close, current


def both(card, code, category, name, start, life, res, orig, **kw):
    return Card(card, code, category, name, start, life, res, orig, **kw)


def added(card, code, category, name, start, life, res, orig, **kw):
    """期末新增（期初不在册）。"""
    return Card(card, code, category, name, start, None, None, None,
                life_close=life, res_close=res, orig_close=orig, **kw)


def removed(card, code, category, name, start, life, res, orig, **kw):
    """本年处置（期末不在册）。"""
    return Card(card, code, category, name, start, life, res, orig,
                life_close=None, res_close=None, orig_close=None, **kw)


# ---------------------------------------------------------------------------
# 00_综合场景
# ---------------------------------------------------------------------------
# 检查点编号对应 README「预期结果」：
#   T1 对冲变动   T2 小主体被稀释   T3 寿命变动   T4 类别重分类   T5 本年新增
#   T6 本年处置   T7 仅期末存在的主体   T8 仅期初存在的主体   T9 公司 ID 留空
#   T10 重号卡片  T11 疑似费用化   T12 ≤12 月卡片   T13 原值调增 / 部分处置
COMPREHENSIVE = [
    # ---- 甲公司 0010 ----
    both("A001", "0010", "机器设备", "数控加工中心", "2019-05-20", 120, 0.05, 600000, res_close=0.10),  # T1
    both("A002", "0010", "机器设备", "空压机", "2020-03-10", 120, 0.05, 300000, res_close=0.10),        # T1
    both("A003", "0010", "机器设备", "车间配电柜", "2021-07-01", 120, 0.05, 100000, res_close=0.10),    # T1
    both("A009", "0010", "房屋建筑物", "甲公司总部大楼", "2015-01-01", 480, 0.05, 50000000),           # T2 的大主体
    both("A010", "0010", "运输设备", "商务车", "2022-04-18", 48, 0.05, 400000, orig_close=500000),      # T13 原值调增
    both("A020", "0010", "电子设备", "会议室一体机", "2023-01-10", 36, 0.05, 60000,
         category_close="办公家具", life_close=60),                                                    # T4
    added("A030", "0010", "机器设备", "激光切割机", "2025-03-15", 120, 0.10, 200000),                  # T5
    removed("A040", "0010", "办公家具", "前台沙发", "2018-09-01", 60, 0.05, 20000),                    # T6
    added("A050", "0010", "办公设备", "车间低值工装", "2025-07-01", 10, 0.05, 8000),                   # T12 + T11
    added("A060", "0010", "办公设备", "打印机维修配件", "2025-02-10", 36, 0.05, 3000),                 # T11 两个关键词
    added("A061", "0010", "办公设备", "办公用品", "2025-08-05", 36, 0.05, 1200),                      # T11
    added("A062", "0010", "办公设备", "电脑耗材", "2025-09-12", 36, 0.05, 2500),                      # T11
    removed("A070", "0010", "办公设备", "维修用工具", "2024-06-01", 36, 0.05, 2000),                  # 已处置，不应进疑似费用化
    both("A080", "0010", "办公设备", "旧打印机", "2024-03-03", 36, 0.05, 1800, name_close="打印机"),  # 改名后无关键词
    removed("1001", "0010", "办公家具", "甲公司文件柜", "2022-10-10", 60, 0.05, 15000),               # T10 与乙公司重号
    both("1002", "0010", "房屋建筑物", "甲公司仓库", "2021-03-01", 480, 0.05, 2000000),               # T10 与乙公司重号
    # ---- 乙公司 0020 ----
    both("B001", "0020", "机器设备", "注塑机", "2018-06-01", 120, 0.10, 600000, res_close=0.05),      # T1
    both("B002", "0020", "机器设备", "包装线", "2019-11-20", 120, 0.10, 300000, res_close=0.05),      # T1
    both("B003", "0020", "机器设备", "空压机", "2020-08-15", 120, 0.10, 100000, res_close=0.05),      # T1
    both("B010", "0020", "房屋建筑物", "乙公司厂房", "2017-12-01", 480, 0.05, 500000, res_close=0.10),  # T2
    both("B020", "0020", "运输设备", "货车", "2023-05-06", 48, 0.05, 800000, life_close=36),          # T3
    added("B030", "0020", "电子设备", "服务器", "2025-06-01", 36, 0.05, 30000),                       # T5
    both("B040", "0020", "电子设备", "交换机", "2022-02-14", 36, 0.05, 50000, code_open=""),         # T9 仅期初留空
    added("B050", "0020", "办公设备", "硒鼓", "2025-01-08", 36, 0.05, 800),                          # T11
    added("B051", "0020", "办公设备", "墨盒", "2025-01-08", 36, 0.05, 600),                          # T11
    added("B052", "0020", "办公设备", "键盘鼠标套装", "2025-01-08", 36, 0.05, 400),                   # T11 两个关键词
    added("B053", "0020", "办公设备", "U盘", "2025-01-08", 36, 0.05, 200),                           # T11
    added("B054", "0020", "办公设备", "移动硬盘", "2025-01-08", 36, 0.05, 700),                      # T11
    added("B055", "0020", "办公设备", "礼品展示柜", "2025-04-01", 36, 0.05, 5000),                   # T11
    added("B056", "0020", "办公设备", "空调维护服务费", "2025-05-05", 36, 0.05, 9800),                # T11 两个关键词
    added("B057", "0020", "办公设备", "软件许可", "2025-10-10", 36, 0.05, 45000),                    # T11
    added("1001", "0020", "运输设备", "乙公司叉车", "2025-05-20", 48, 0.05, 250000),                 # T10 与甲公司重号
    both("1002", "0020", "电子设备", "乙公司电脑", "2020-01-15", 36, 0.05, 30000),                   # T10 与甲公司重号
    # ---- 丙公司 0030：本年新纳入合并范围，仅期末存在 ----
    added("C001", "0030", "电子设备", "丙公司电脑", "2024-05-06", 36, 0.05, 300000),                  # T7
    added("C002", "0030", "房屋建筑物", "丙公司厂房", "2020-10-01", 480, 0.05, 3000000),              # T7
    # ---- 丁公司 0040：本年处置子公司，仅期初存在 ----
    removed("D001", "0040", "办公家具", "丁公司办公桌椅", "2019-03-03", 60, 0.05, 300000),          # T8
    # ---- 公司代码留空 ----
    both("Z010", "", "办公设备", "清洁工具", "2024-01-15", 36, 0.05, 1500),                          # T9 + T11
    both("Z011", "", "办公设备", "u盘", "2024-02-20", 36, 0.05, 100),                                # 小写关键词（观察项）
    both("Z020", "", "办公家具", "员工更衣柜", "2023-06-01", 60, 0.05, 12000, orig_close=7000),      # T9 + T13 部分处置
]

# ---------------------------------------------------------------------------
# 01_对冲变动（最小示例）：两家公司同类、同寿命、同原值，残值率反向变动
# ---------------------------------------------------------------------------
OFFSET = [
    both("A001", "0010", "机器设备", "数控车床", "2019-05-20", 120, 0.05, 1000000, res_close=0.10),
    both("B001", "0020", "机器设备", "数控铣床", "2019-06-01", 120, 0.10, 1000000, res_close=0.05),
]

# ---------------------------------------------------------------------------
# 02_单主体
# ---------------------------------------------------------------------------
# 公司列恒定的判定至少要看 8 行有值的单元格，所以这里放满 8 张卡片。
SINGLE = [
    both("A001", "0010", "房屋建筑物", "甲公司总部大楼", "2015-01-01", 480, 0.05, 3000000),
    both("A002", "0010", "机器设备", "数控加工中心", "2019-05-20", 120, 0.05, 500000, res_close=0.10),
    both("A003", "0010", "机器设备", "空压机", "2020-03-10", 120, 0.05, 300000, res_close=0.10),
    both("A004", "0010", "运输设备", "商务车", "2022-04-18", 48, 0.05, 400000),
    both("A005", "0010", "运输设备", "货车", "2023-05-06", 48, 0.05, 350000),
    both("A006", "0010", "电子设备", "服务器", "2022-02-14", 36, 0.05, 80000),
    both("A007", "0010", "办公家具", "办公桌椅", "2018-09-01", 60, 0.05, 45000),
    both("A008", "0010", "办公设备", "打印机", "2024-03-03", 36, 0.05, 12000),
]

# ---------------------------------------------------------------------------
# 03_两期标识类型不一致：期初只有公司代码，期末只有公司名称
# ---------------------------------------------------------------------------
MISMATCH = [
    both("A001", "0010", "机器设备", "数控加工中心", "2019-05-20", 120, 0.05, 100000),
    both("B001", "0020", "机器设备", "注塑机", "2018-06-01", 120, 0.10, 80000, res_close=0.05),
    removed("B002", "0020", "机器设备", "旧注塑机", "2016-03-01", 120, 0.05, 30000),
]

# ---------------------------------------------------------------------------
# 04_公司列叫「所属公司」：不在自动识别词表内
# ---------------------------------------------------------------------------
UNLISTED = list(OFFSET)


def headers(kind, company_header):
    """kind: open / close。company_header 为公司列表头（None 表示没有公司列）。"""
    code, name = ("公司代码", "公司名称") if kind == "open" else ("公司编码", "公司名称")
    if company_header == "code":
        return [code] + BASE_HEADERS
    if company_header == "name":
        return [name] + BASE_HEADERS
    if company_header:
        return [company_header] + BASE_HEADERS
    return list(BASE_HEADERS)


def company_value(card, kind, company_header):
    code = card.code_open if kind == "open" else card.code_close
    if company_header == "name":
        return COMPANY_NAMES.get(code)
    if company_header in ("code", None) or company_header.startswith("公司"):
        return code
    return code


def write_list(path, kind, cards, company_header, sort_key):
    wb = Workbook()
    ws = wb.active
    ws.title = "固定资产清单"
    head = headers(kind, company_header)
    ws.append(head)
    for card in sorted([c for c in cards if getattr(c, "in_" + kind)], key=sort_key):
        dep_open, dep_close, current = card.depreciation()
        suffix = "open" if kind == "open" else "close"
        life, res, orig = (getattr(card, f"{f}_{suffix}") for f in ("life", "res", "orig"))
        dep = dep_open if kind == "open" else dep_close
        values = [
            card.card,
            getattr(card, "cat_" + suffix),
            getattr(card, "name_" + suffix),
            card.start,
            life,
            res,
            orig,
            dep,
            0 if kind == "open" else current,
        ]
        if company_header:
            values.insert(0, company_value(card, kind, company_header))
        ws.append(values)
    for index, cell in enumerate(ws[1], start=1):
        cell.font = Font(bold=True)
        cell.fill = PatternFill("solid", fgColor="E9EEF5")
        cell.alignment = Alignment(horizontal="center")
        ws.column_dimensions[get_column_letter(index)].width = 16 if index > 1 else 14
        for row in range(2, ws.max_row + 1):
            ws.cell(row=row, column=index).alignment = Alignment(horizontal="left" if index <= 4 else "right")
    for row in range(2, ws.max_row + 1):
        res_col = head.index("残值率") + 1
        ws.cell(row=row, column=res_col).number_format = "0.0%"
        for col in ("原值", "累计折旧", "本年折旧"):
            ws.cell(row=row, column=head.index(col) + 1).number_format = "#,##0.00"
        if company_header:
            ws.cell(row=row, column=1).number_format = "@"
    ws.freeze_panes = "A2"
    wb.save(path)


def build(name, cards, open_header, close_header, close_sort="start"):
    folder = os.path.join(os.path.dirname(os.path.abspath(__file__)), name)
    os.makedirs(folder, exist_ok=True)
    by_company_card = lambda c: ((c.code_open or "zzzz"), c.card)
    by_start_card = lambda c: (c.start, c.card, c.code_open or "")
    write_list(os.path.join(folder, "期初清单.xlsx"), "open", cards, open_header, by_company_card)
    write_list(os.path.join(folder, "期末清单.xlsx"), "close", cards, close_header,
               by_start_card if close_sort == "start" else by_company_card)
    print(f"已生成 {name}：期初 {sum(c.in_open for c in cards)} 张，期末 {sum(c.in_close for c in cards)} 张")


def main():
    # 综合场景的期末清单按入账日期排序（与期初按公司排序不同），使重号卡片在
    # 只用卡片编号匹配时被错配到另一家公司——这是 T10 要暴露的情况。
    build("00_综合场景", COMPREHENSIVE, "code", "code", close_sort="start")
    build("01_对冲变动", OFFSET, "code", "code", close_sort="company")
    build("02_单主体", SINGLE, "code", "code", close_sort="company")
    build("03_两期标识类型不一致", MISMATCH, "code", "name", close_sort="company")
    build("04_公司列叫所属公司", UNLISTED, "所属公司", "所属公司", close_sort="company")


if __name__ == "__main__":
    main()
