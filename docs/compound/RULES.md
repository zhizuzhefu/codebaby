# 项目规则（dev-ce-sdd 沉淀）
> 写 spec、实现、审查时都会读这份文件。违反任何一条按 Important 处理。保持精简，越多越没人读。

## 提交

- R-da23 提交后的源文件必须自己能编译：括号和 match 要在这次 diff 的结果里闭合、穷尽，不能靠工作区里没进提交的半截来补。来源：docs/compound/solutions/verify/2026-12-02-clean-tree-check.md · 2026-12-02

## Web

- R-343a Web 的文字、占位文字、testId 和 css，在行内容器里必须按页面脚本命中的元素选目标，不能改成按无障碍角色筛选；查找根既不是元素也不是文档时先升到父元素，元素根自己满足条件时选择器结果要包含它。来源：docs/compound/solutions/web/2026-12-02-within-dom-not-role.md · 2026-12-02
- R-40d3 Web 一次滚动要让页面收到完整滚轮，但净位移只保留一截；不要把同一截位移再完整滚一遍，只补滚轮没吃掉的差值。来源：docs/compound/solutions/web/2026-12-02-wheel-scroll-remainder.md · 2026-12-02
