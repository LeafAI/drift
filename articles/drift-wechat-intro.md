# Drift：用纯 Rust 重新设计一个「可组合」的 AI Agent

> 本文面向开发者，介绍 Drift 的设计初衷、目标与核心优势。文中配图均为直接嵌入的 SVG，可在支持内联 SVG 渲染的 Markdown / 网页环境中查看；如需发布到微信公众号，请先将 SVG 转换为图片再排版。

## 引子：我们为什么又要造一个 Agent 框架

过去两年，AI Agent 框架多到数不过来。几乎每一个都在解决同一批问题：怎么调用工具、怎么管理上下文、怎么接入模型。但当我们真正把这些框架用进日常开发工作流时，会撞上几个很朴素、却始终没被认真解决的痛点：

- **启动慢、依赖重**。大多数 Agent 运行时构建在解释型语言之上，一次简单的 `pip install` / `npm install` 就要拉下来几百 MB 依赖，冷启动动辄几秒。
- **协议各自为政**。每个编辑器、每个 IDE 都有自己的一套 Agent 接入方式，Agent 作者要为每一个客户端单独适配。
- **分发是门玄学**。给同事装一个 Agent，经常变成「先装 Python，再配虚拟环境，再解决版本冲突」的手工作业。

Drift 的起点很简单：**如果 Agent Client Protocol（ACP）已经把「客户端 ↔ Agent」的通信协议标准化了，那为什么不用一门编译型、无 GC 停顿、能编译成单文件可执行程序的语言，把 Agent 本身也做成一个「装上就能用」的原生程序？** 这就是 Drift——一个用纯 Rust 编写、原生说 ACP 协议的可组合 AI Agent。

<svg width="800" height="450" viewBox="0 0 800 450" xmlns="http://www.w3.org/2000/svg" font-family="'PingFang SC','Microsoft YaHei','Helvetica Neue',Arial,sans-serif">
  <defs>
    <marker id="arrow1" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
      <path d="M0,0 L10,5 L0,10 z" fill="#38BDF8"/>
    </marker>
  </defs>
  <rect width="800" height="450" rx="20" fill="#0B1220" stroke="#1E293B" stroke-width="1"/>
  <text x="48" y="40" font-size="13" letter-spacing="2" fill="#F0803C" font-weight="700">01 · 设计初衷</text>
  <text x="48" y="72" font-size="26" fill="#F8FAFC" font-weight="700">从「装环境」到「装一个二进制」</text>

  <!-- Left column: pain points -->
  <text x="48" y="112" font-size="15" fill="#F87171" font-weight="700">传统方案的困境</text>
  <g font-size="13" fill="#CBD5E1">
    <rect x="48" y="128" width="330" height="66" rx="10" fill="#1E1418" stroke="#3F1D24"/>
    <text x="66" y="152" font-size="14" fill="#F8FAFC" font-weight="600">解释型运行时</text>
    <text x="66" y="174">依赖重、冷启动慢，部署前先装一堆环境</text>

    <rect x="48" y="204" width="330" height="66" rx="10" fill="#1E1418" stroke="#3F1D24"/>
    <text x="66" y="228" font-size="14" fill="#F8FAFC" font-weight="600">协议各自为政</text>
    <text x="66" y="250">每个客户端一套接入方式，适配成本线性增长</text>

    <rect x="48" y="280" width="330" height="66" rx="10" fill="#1E1418" stroke="#3F1D24"/>
    <text x="66" y="304" font-size="14" fill="#F8FAFC" font-weight="600">分发困难</text>
    <text x="66" y="326">给同事装一个 Agent 变成手工运维</text>
  </g>

  <!-- Arrow -->
  <line x1="398" y1="240" x2="452" y2="240" stroke="#38BDF8" stroke-width="3" marker-end="url(#arrow1)"/>
  <text x="425" y="220" font-size="12" fill="#38BDF8" text-anchor="middle">范式转变</text>

  <!-- Right column: Drift -->
  <text x="452" y="112" font-size="15" fill="#4ADE80" font-weight="700">Drift 的答案</text>
  <g font-size="13" fill="#CBD5E1">
    <rect x="452" y="128" width="300" height="66" rx="10" fill="#0F1F17" stroke="#1F3F2C"/>
    <text x="470" y="152" font-size="14" fill="#F8FAFC" font-weight="600">纯 Rust 编译</text>
    <text x="470" y="174">单文件二进制，毫秒级启动，无运行时依赖</text>

    <rect x="452" y="204" width="300" height="66" rx="10" fill="#0F1F17" stroke="#1F3F2C"/>
    <text x="470" y="228" font-size="14" fill="#F8FAFC" font-weight="600">ACP 原生协议</text>
    <text x="470" y="250">一次实现协议，处处可被 IDE / 终端接入</text>

    <rect x="452" y="280" width="300" height="66" rx="10" fill="#0F1F17" stroke="#1F3F2C"/>
    <text x="470" y="304" font-size="14" fill="#F8FAFC" font-weight="600">开箱即分发</text>
    <text x="470" y="326">跨平台原生包，装完直接用</text>
  </g>

  <text x="752" y="430" font-size="13" fill="#475569" text-anchor="end">DRIFT</text>
</svg>

## 一、设计目标：四根支柱

Drift 在设计之初就明确了四个不打算妥协的目标，它们共同决定了后面所有的技术选型：

1. **可组合（Composable）**——工具（tool）、循环（loop / workflow）、脚本（Drift Script）都是可以自由拼装的构件，而不是写死在框架内部的黑盒逻辑。
2. **ACP 原生**——Agent Client Protocol 不是「适配层」，而是 Drift 从第一天起就基于 stdio JSON-RPC 实现的第一等公民协议。
3. **多模型供应商**——通过 [aisdk.rs](https://github.com/jonaskahn/aisdk.rs) 桥接层，一套代码即可对接 OpenAI、Anthropic、DeepSeek、Ollama 等 70+ 家模型供应商，模型可以按需切换，不绑定单一厂商。
4. **纯 Rust**——内存安全、没有 GC 停顿、编译产物是跨平台的单一可执行文件，天然适合作为长期驻留的 Agent 进程。

<svg width="800" height="450" viewBox="0 0 800 450" xmlns="http://www.w3.org/2000/svg" font-family="'PingFang SC','Microsoft YaHei','Helvetica Neue',Arial,sans-serif">
  <rect width="800" height="450" rx="20" fill="#0B1220" stroke="#1E293B" stroke-width="1"/>
  <text x="48" y="40" font-size="13" letter-spacing="2" fill="#F0803C" font-weight="700">02 · 设计目标</text>
  <text x="48" y="72" font-size="26" fill="#F8FAFC" font-weight="700">四根支柱，缺一不可</text>

  <!-- card template repeated 4x -->
  <g>
    <rect x="48" y="108" width="336" height="140" rx="14" fill="#111827" stroke="#1F2937"/>
    <circle cx="82" cy="146" r="16" fill="#F0803C"/>
    <path d="M74,146 h16 M82,138 v16" stroke="#0B1220" stroke-width="3"/>
    <text x="108" y="152" font-size="17" fill="#F8FAFC" font-weight="700">可组合 Composable</text>
    <text x="82" y="184" font-size="13" fill="#94A3B8">工具 · 循环 · 脚本</text>
    <text x="82" y="206" font-size="13" fill="#CBD5E1">一切都是可拼装的构件，而非写死的黑盒</text>
    <text x="82" y="228" font-size="13" fill="#CBD5E1">流程 = 你组合出来的样子</text>
  </g>

  <g>
    <rect x="416" y="108" width="336" height="140" rx="14" fill="#111827" stroke="#1F2937"/>
    <circle cx="450" cy="146" r="16" fill="#38BDF8"/>
    <rect x="443" y="139" width="14" height="14" rx="3" fill="#0B1220"/>
    <text x="476" y="152" font-size="17" fill="#F8FAFC" font-weight="700">ACP 原生</text>
    <text x="450" y="184" font-size="13" fill="#94A3B8">stdio · JSON-RPC</text>
    <text x="450" y="206" font-size="13" fill="#CBD5E1">协议是第一等公民，而非事后适配层</text>
    <text x="450" y="228" font-size="13" fill="#CBD5E1">一次实现，处处可被客户端接入</text>
  </g>

  <g>
    <rect x="48" y="264" width="336" height="140" rx="14" fill="#111827" stroke="#1F2937"/>
    <circle cx="82" cy="302" r="16" fill="#A78BFA"/>
    <circle cx="76" cy="298" r="4" fill="#0B1220"/>
    <circle cx="88" cy="298" r="4" fill="#0B1220"/>
    <circle cx="82" cy="308" r="4" fill="#0B1220"/>
    <text x="108" y="308" font-size="17" fill="#F8FAFC" font-weight="700">多模型供应商</text>
    <text x="82" y="340" font-size="13" fill="#94A3B8">aisdk.rs · 70+ providers</text>
    <text x="82" y="362" font-size="13" fill="#CBD5E1">OpenAI / Anthropic / DeepSeek / Ollama…</text>
    <text x="82" y="384" font-size="13" fill="#CBD5E1">一套代码，随时切换模型</text>
  </g>

  <g>
    <rect x="416" y="264" width="336" height="140" rx="14" fill="#111827" stroke="#1F2937"/>
    <circle cx="450" cy="302" r="16" fill="#F87171"/>
    <path d="M442,302 l6,6 l10,-12" stroke="#0B1220" stroke-width="3" fill="none"/>
    <text x="476" y="308" font-size="17" fill="#F8FAFC" font-weight="700">纯 Rust</text>
    <text x="450" y="340" font-size="13" fill="#94A3B8">内存安全 · 无 GC 停顿</text>
    <text x="450" y="362" font-size="13" fill="#CBD5E1">编译为单一可执行文件</text>
    <text x="450" y="384" font-size="13" fill="#CBD5E1">跨平台分发，天然适合常驻进程</text>
  </g>
</svg>

## 二、架构总览：分层但不臃肿

Drift 的代码库是一个 Cargo workspace，按职责拆成若干 crate，边界清晰：

- **`drift`**——二进制入口与 CLI，承载 ACP server（`acp_server.rs`）、交互式终端 Chat 模式（`chat.rs` 等）、共享的斜杠命令系统（`slash.rs`）与配置加载。
- **`drift-core`**——循环 / 工作流引擎、会话管理与持久化、上下文压缩（compaction）、细粒度权限模型。
- **`drift-tools`**——25+ 个 ACP 兼容的内置工具，以及连接外部 MCP Server 的客户端。
- **`drift-provider`**——对 aisdk.rs 的桥接封装，统一多供应商的模型调用接口。
- **`drift-script` 系列**（`drift-script` / `drift-script-ai` / `drift-script-stdlib` / `drift-script-signing` / `drift-lsp`）——一门内嵌的、专为 Agent 工作流设计的脚本语言及其生态。

客户端（IDE、编辑器插件、终端）通过 ACP 协议与 `drift` 二进制通信，二进制内部再把请求分发给核心引擎、工具层和模型桥接层。

<svg width="800" height="450" viewBox="0 0 800 450" xmlns="http://www.w3.org/2000/svg" font-family="'PingFang SC','Microsoft YaHei','Helvetica Neue',Arial,sans-serif">
  <defs>
    <marker id="arrow3" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
      <path d="M0,0 L10,5 L0,10 z" fill="#38BDF8"/>
    </marker>
  </defs>
  <rect width="800" height="450" rx="20" fill="#0B1220" stroke="#1E293B" stroke-width="1"/>
  <text x="48" y="34" font-size="13" letter-spacing="2" fill="#F0803C" font-weight="700">03 · 架构总览</text>
  <text x="48" y="62" font-size="24" fill="#F8FAFC" font-weight="700">分层清晰，边界不模糊</text>

  <!-- Row 1: clients -->
  <rect x="48" y="80" width="220" height="40" rx="8" fill="#111827" stroke="#334155"/>
  <text x="158" y="105" font-size="13" fill="#E2E8F0" text-anchor="middle">IDE / 编辑器插件</text>
  <rect x="290" y="80" width="220" height="40" rx="8" fill="#111827" stroke="#334155"/>
  <text x="400" y="105" font-size="13" fill="#E2E8F0" text-anchor="middle">终端 Chat 模式</text>
  <rect x="532" y="80" width="220" height="40" rx="8" fill="#111827" stroke="#334155"/>
  <text x="642" y="105" font-size="13" fill="#E2E8F0" text-anchor="middle">其它 ACP 客户端</text>

  <line x1="400" y1="120" x2="400" y2="148" stroke="#38BDF8" stroke-width="2.5" marker-end="url(#arrow3)"/>
  <text x="400" y="140" font-size="11" fill="#38BDF8" text-anchor="middle">ACP · stdio JSON-RPC</text>

  <!-- Row 2: drift bin -->
  <rect x="140" y="152" width="520" height="54" rx="10" fill="#1E1B10" stroke="#F0803C"/>
  <text x="400" y="184" font-size="15" fill="#F8FAFC" font-weight="700" text-anchor="middle">drift（二进制）· acp_server / chat / slash / config</text>

  <line x1="400" y1="206" x2="400" y2="232" stroke="#38BDF8" stroke-width="2.5" marker-end="url(#arrow3)"/>

  <!-- Row 3: core layers -->
  <rect x="48" y="236" width="220" height="76" rx="10" fill="#111827" stroke="#334155"/>
  <text x="158" y="260" font-size="13" fill="#F8FAFC" font-weight="700" text-anchor="middle">drift-core</text>
  <text x="158" y="280" font-size="11" fill="#94A3B8" text-anchor="middle">Loop/Workflow 引擎</text>
  <text x="158" y="296" font-size="11" fill="#94A3B8" text-anchor="middle">会话 · 压缩 · 权限</text>

  <rect x="290" y="236" width="220" height="76" rx="10" fill="#111827" stroke="#334155"/>
  <text x="400" y="260" font-size="13" fill="#F8FAFC" font-weight="700" text-anchor="middle">drift-tools</text>
  <text x="400" y="280" font-size="11" fill="#94A3B8" text-anchor="middle">25+ 内置工具</text>
  <text x="400" y="296" font-size="11" fill="#94A3B8" text-anchor="middle">MCP Client</text>

  <rect x="532" y="236" width="220" height="76" rx="10" fill="#111827" stroke="#334155"/>
  <text x="642" y="260" font-size="13" fill="#F8FAFC" font-weight="700" text-anchor="middle">drift-provider</text>
  <text x="642" y="280" font-size="11" fill="#94A3B8" text-anchor="middle">aisdk.rs 桥接</text>
  <text x="642" y="296" font-size="11" fill="#94A3B8" text-anchor="middle">供应商工厂</text>

  <line x1="158" y1="312" x2="158" y2="338" stroke="#38BDF8" stroke-width="2" marker-end="url(#arrow3)"/>
  <line x1="400" y1="312" x2="400" y2="338" stroke="#38BDF8" stroke-width="2" marker-end="url(#arrow3)"/>
  <line x1="642" y1="312" x2="642" y2="338" stroke="#38BDF8" stroke-width="2" marker-end="url(#arrow3)"/>

  <!-- Row 4: outside world -->
  <rect x="48" y="342" width="220" height="52" rx="10" fill="#0F1F17" stroke="#1F3F2C"/>
  <text x="158" y="373" font-size="12" fill="#4ADE80" text-anchor="middle">文件系统 · Shell</text>

  <rect x="290" y="342" width="220" height="52" rx="10" fill="#0F1F17" stroke="#1F3F2C"/>
  <text x="400" y="373" font-size="12" fill="#4ADE80" text-anchor="middle">外部 MCP Servers</text>

  <rect x="532" y="342" width="220" height="52" rx="10" fill="#0F1F17" stroke="#1F3F2C"/>
  <text x="642" y="373" font-size="12" fill="#4ADE80" text-anchor="middle">LLM 供应商（70+）</text>

  <text x="752" y="430" font-size="13" fill="#475569" text-anchor="end">DRIFT</text>
</svg>

## 三、核心能力一：Loop / Workflow 引擎——用 YAML 描述可复现的 Agent 行为

在 Drift 里，**Loop（循环）是最小的工作单元**。一个 Loop 用 YAML 声明式地描述：

- 可用的工具（内置工具 + MCP 工具）
- 要达成的主目标（primary goal）
- 用于衡量进度的检查点（progress prompts）
- 终止条件（`GoalCheck` / `NoToolCalls` / `MaxIterations`）
- 是否需要人工确认才能结束
- 增量记忆（带去重的 per-loop memory）

这也是 Drift 另一个重要的设计初衷：**把智能体的能力定义为 Loop，而不是一堆松散的 Skill 描述。** 纯 Skill 式的抽象通常只回答「智能体会做什么」，却很少强制回答「什么时候算做完」——完成标准往往交给模型自由发挥，同一个 Skill 在不同会话里可能跑三步就停，也可能跑三十步还不停。Loop 把这件事变成了结构化字段：`termination` 显式声明 `GoalCheck` / `NoToolCalls` / `MaxIterations` 这几种可以组合使用的终止条件，配合进度检查点和可选的人工确认，让「智能体完成了」变成一个可以被检测、被复现、也能被 Review 的判定，而不是一句自然语言里的模糊承诺。这让基于 Loop 构建出来的智能体行为，比单纯堆叠 Skill 描述更可靠、更可预测。

```yaml
name: code_review
description: Review source code for bugs and issues
goal: Identify bugs, security issues, and style violations in the codebase
tools:
  - file_read
  - file_grep
  - shell_exec
termination:
  - type: GoalCheck
    config:
      prompt: "Have you completed the review?"
  - type: MaxIterations
    config:
      max: 10
```

这意味着同一套 Agent 行为可以被完整地写进版本控制、被 code review、被复用——而不是散落在一堆临时 prompt 里。

<svg width="800" height="450" viewBox="0 0 800 450" xmlns="http://www.w3.org/2000/svg" font-family="'PingFang SC','Microsoft YaHei','Helvetica Neue',Arial,sans-serif">
  <defs>
    <marker id="arrow4" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
      <path d="M0,0 L10,5 L0,10 z" fill="#38BDF8"/>
    </marker>
  </defs>
  <rect width="800" height="450" rx="20" fill="#0B1220" stroke="#1E293B" stroke-width="1"/>
  <text x="48" y="34" font-size="13" letter-spacing="2" fill="#F0803C" font-weight="700">04 · Loop 引擎</text>
  <text x="48" y="62" font-size="24" fill="#F8FAFC" font-weight="700">目标驱动的可复现生命周期</text>

  <rect x="40" y="100" width="130" height="64" rx="10" fill="#111827" stroke="#334155"/>
  <text x="105" y="126" font-size="13" fill="#F8FAFC" text-anchor="middle" font-weight="700">目标</text>
  <text x="105" y="146" font-size="11" fill="#94A3B8" text-anchor="middle">Primary Goal</text>

  <line x1="170" y1="132" x2="212" y2="132" stroke="#38BDF8" stroke-width="2.5" marker-end="url(#arrow4)"/>

  <rect x="216" y="100" width="150" height="64" rx="10" fill="#1E1B10" stroke="#F0803C"/>
  <text x="291" y="126" font-size="13" fill="#F8FAFC" text-anchor="middle" font-weight="700">工具调用循环</text>
  <text x="291" y="146" font-size="11" fill="#F0803C" text-anchor="middle">Tool Calls</text>

  <path d="M366,148 C 400,190 340,190 300,164" stroke="#38BDF8" stroke-width="2" fill="none" marker-end="url(#arrow4)"/>
  <text x="380" y="185" font-size="11" fill="#38BDF8">迭代</text>

  <line x1="370" y1="132" x2="412" y2="132" stroke="#38BDF8" stroke-width="2.5" marker-end="url(#arrow4)"/>

  <rect x="416" y="100" width="150" height="64" rx="10" fill="#111827" stroke="#334155"/>
  <text x="491" y="120" font-size="13" fill="#F8FAFC" text-anchor="middle" font-weight="700">进度检查</text>
  <text x="491" y="140" font-size="11" fill="#94A3B8" text-anchor="middle">Progress Prompt</text>
  <text x="491" y="155" font-size="10" fill="#64748B" text-anchor="middle">测量而非猜测</text>

  <line x1="570" y1="132" x2="612" y2="132" stroke="#38BDF8" stroke-width="2.5" marker-end="url(#arrow4)"/>

  <rect x="616" y="94" width="146" height="76" rx="10" fill="#111827" stroke="#334155"/>
  <text x="689" y="116" font-size="12" fill="#F8FAFC" text-anchor="middle" font-weight="700">终止条件</text>
  <text x="689" y="134" font-size="10" fill="#94A3B8" text-anchor="middle">GoalCheck</text>
  <text x="689" y="148" font-size="10" fill="#94A3B8" text-anchor="middle">NoToolCalls</text>
  <text x="689" y="162" font-size="10" fill="#94A3B8" text-anchor="middle">MaxIterations</text>

  <line x1="689" y1="170" x2="689" y2="212" stroke="#38BDF8" stroke-width="2.5" marker-end="url(#arrow4)"/>

  <rect x="596" y="216" width="166" height="60" rx="10" fill="#1E1418" stroke="#F87171"/>
  <text x="679" y="240" font-size="12" fill="#F8FAFC" text-anchor="middle" font-weight="700">人工确认</text>
  <text x="679" y="258" font-size="10" fill="#F87171" text-anchor="middle">Human-in-the-loop</text>

  <line x1="596" y1="246" x2="230" y2="246" stroke="#4ADE80" stroke-width="2.5" marker-end="url(#arrow4)"/>

  <rect x="60" y="216" width="170" height="60" rx="10" fill="#0F1F17" stroke="#1F3F2C"/>
  <text x="145" y="240" font-size="12" fill="#F8FAFC" text-anchor="middle" font-weight="700">记忆沉淀</text>
  <text x="145" y="258" font-size="10" fill="#4ADE80" text-anchor="middle">增量 Memory · 去重</text>

  <text x="48" y="330" font-size="13" fill="#CBD5E1">整个生命周期都由 YAML 声明——可版本化、可 Review、可复用。</text>
  <text x="752" y="430" font-size="13" fill="#475569" text-anchor="end">DRIFT</text>
</svg>

## 四、核心能力二：内置工具、细粒度权限与 MCP 生态

Drift 内置 **25+ 个 ACP 兼容工具**，覆盖四类高频场景：

- **文件操作**：`file_read` / `file_write` / `file_edit` / `file_glob` / `file_grep` / `file_search` 等
- **目录操作**：`directory_create` / `directory_list`
- **Shell 与网络**：`shell_exec` / `web_fetch` / `web_download`
- **MCP 外部工具**：通过内建的 MCP Client 自动连接外部 MCP Server，把生态里已有的工具无缝纳入同一个权限体系

所有工具调用都要先经过 `drift-core` 的**细粒度权限模型**（`PermissionSet` / `Permission`）——工具本身声明它需要哪些权限，引擎在真正执行前做统一裁决，而不是让每个工具各写各的安全检查。这让「新增一个工具」和「审计一个 Agent 能做什么」都变成结构化的事情，而不是读代码猜测。

<svg width="800" height="450" viewBox="0 0 800 450" xmlns="http://www.w3.org/2000/svg" font-family="'PingFang SC','Microsoft YaHei','Helvetica Neue',Arial,sans-serif">
  <defs>
    <marker id="arrow5" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
      <path d="M0,0 L10,5 L0,10 z" fill="#38BDF8"/>
    </marker>
  </defs>
  <rect width="800" height="450" rx="20" fill="#0B1220" stroke="#1E293B" stroke-width="1"/>
  <text x="48" y="34" font-size="13" letter-spacing="2" fill="#F0803C" font-weight="700">05 · 工具与权限</text>
  <text x="48" y="62" font-size="24" fill="#F8FAFC" font-weight="700">25+ 内置工具，统一权限裁决</text>

  <g font-size="12" fill="#E2E8F0">
    <rect x="48" y="96" width="200" height="60" rx="10" fill="#111827" stroke="#334155"/>
    <text x="148" y="120" text-anchor="middle" font-weight="700" fill="#F8FAFC">文件操作</text>
    <text x="148" y="140" text-anchor="middle" fill="#94A3B8">read / write / edit / glob</text>

    <rect x="48" y="168" width="200" height="60" rx="10" fill="#111827" stroke="#334155"/>
    <text x="148" y="192" text-anchor="middle" font-weight="700" fill="#F8FAFC">目录操作</text>
    <text x="148" y="212" text-anchor="middle" fill="#94A3B8">create / list</text>

    <rect x="48" y="240" width="200" height="60" rx="10" fill="#111827" stroke="#334155"/>
    <text x="148" y="264" text-anchor="middle" font-weight="700" fill="#F8FAFC">Shell &amp; Web</text>
    <text x="148" y="284" text-anchor="middle" fill="#94A3B8">shell_exec / web_fetch</text>

    <rect x="48" y="312" width="200" height="60" rx="10" fill="#111827" stroke="#334155"/>
    <text x="148" y="336" text-anchor="middle" font-weight="700" fill="#F8FAFC">MCP 外部工具</text>
    <text x="148" y="356" text-anchor="middle" fill="#94A3B8">自动连接外部 MCP Server</text>
  </g>

  <line x1="252" y1="126" x2="336" y2="200" stroke="#475569" stroke-width="1.5"/>
  <line x1="252" y1="198" x2="336" y2="212" stroke="#475569" stroke-width="1.5"/>
  <line x1="252" y1="270" x2="336" y2="224" stroke="#475569" stroke-width="1.5"/>
  <line x1="252" y1="342" x2="336" y2="236" stroke="#475569" stroke-width="1.5"/>

  <!-- Gate -->
  <path d="M340,190 h120 v70 h-120 z" fill="#1E1B10" stroke="#F0803C" stroke-width="2"/>
  <path d="M400,190 v70 M340,225 h120" stroke="#F0803C" stroke-width="1"/>
  <text x="400" y="215" font-size="13" fill="#F8FAFC" text-anchor="middle" font-weight="700">权限门</text>
  <text x="400" y="235" font-size="10" fill="#F0803C" text-anchor="middle">PermissionSet</text>
  <text x="400" y="250" font-size="10" fill="#F0803C" text-anchor="middle">统一裁决</text>

  <line x1="460" y1="225" x2="536" y2="225" stroke="#38BDF8" stroke-width="2.5" marker-end="url(#arrow5)"/>

  <!-- Agent -->
  <circle cx="612" cy="225" r="48" fill="#0F1F17" stroke="#4ADE80" stroke-width="2"/>
  <circle cx="600" cy="212" r="6" fill="#4ADE80"/>
  <circle cx="624" cy="212" r="6" fill="#4ADE80"/>
  <path d="M596,236 q16,14 32,0" stroke="#4ADE80" stroke-width="3" fill="none"/>
  <text x="612" y="290" font-size="12" fill="#4ADE80" text-anchor="middle">Agent 执行</text>

  <text x="48" y="410" font-size="13" fill="#CBD5E1">工具声明所需权限，引擎在执行前统一裁决 —— 新增工具与审计能力都变成结构化的事。</text>
  <text x="752" y="430" font-size="13" fill="#475569" text-anchor="end">DRIFT</text>
</svg>

## 五、核心能力三：Drift Script——为 Agent 工作流定制的嵌入式脚本语言

当 YAML 描述的 Loop 不够灵活时，Drift 提供了一门更进一步的能力：**Drift Script**，一门专为 AI Agent 工作流和工具调用设计的、类 JavaScript 语法的内嵌脚本语言。它由几个协作的 crate 组成：

- **`drift-script`**——语法解析器与高层中间表示（HIR），以及执行 HIR 的解释器 / 虚拟机。
- **`drift-script-stdlib`**——标准库绑定：文件系统、Shell、HTTP、JSON、日志、console 等常见能力。
- **`drift-script-ai`**——AI 专用绑定：让脚本可以直接操作 ACP 会话、调用 MCP 工具、驱动 LLM 生成、编排 Workflow 引擎。
- **`drift-script-signing`**——基于 **Ed25519** 的脚本签名与验签，`.drift` 脚本文件可以被签名，运行前校验来源可信，避免「随手下载一个脚本就执行」的供应链风险。
- **`drift-lsp`**——配套的 Language Server，让编辑器里编写 Drift Script 也能拥有语法高亮、补全等智能提示体验。

换句话说：简单场景写 YAML Loop，复杂场景写 Drift Script，两者共享同一套工具、权限与会话体系——**可组合**这个设计目标在这里体现得最完整。这里有两个尤其值得展开的重点能力：

**1. 快速定制智能体，无需重新编译。** `drift run <script>.drift` 会直接用 `drift-script` 的解释器执行脚本——写完就能跑，不需要重新编译 `drift` 二进制本身。脚本里可以调用 `acp.*` 管理 ACP 会话、`llm.*` 触发模型生成、`mcp.*` 调用外部 MCP 工具、`workflow.*` 编排多步骤流程；更进一步，`tool.register()` / `provider.register()` / `llm.use()` 还能让脚本在运行时**动态注册自定义工具、自定义 LLM Provider、请求前后置中间件**，相当于几行脚本就拼出一个定制化的智能体。同样的脚本片段也能作为 Workflow 的一个步骤，内嵌在正在运行的 ACP 会话中执行。`.drift` 脚本还支持 Ed25519 签名校验，避免直接跑来源不可信的脚本。

**2. 手动记忆管理。** `memory.user.add / list / get / update / delete` 与 `memory.project.*` 绑定，让脚本可以显式增删改记忆条目（而不是完全交给模型自动决定记什么），条目按内容哈希去重，分别落盘到 `~/.drift/memories.yaml`（用户级）与项目级的 `memories.yaml`。一旦写入，这些记忆会在后续的 `llm.chat()` 调用中自动拼进系统上下文，成为模型持续可见的长期记忆。

需要说明的是，交互式 Chat 模式里并**没有**对应的 `/memory` 命令，这是刻意的设计取舍，而不是遗漏：Chat 模式的 `/mark`、`/unmark`、`/recent`（下一节会介绍）管理的是「当前会话的哪些历史消息不能被自动压缩摘要掉」，服务的是单次会话内的上下文取舍；而 `memory.*` 管理的是跨会话、需要被显式判断才值得长期保留的结构化记忆。把长期记忆的写入放进脚本、而不是让人在聊天过程中顺手加一条，本身就是为了避免记忆被随意、低质量地写入——两者分工明确，并不是同一件事的两种实现。

当前 `memory.user.*` / `memory.project.*` 只做了两级分层，粒度还比较粗。一个自然的强化方向是按内容类型进一步细分记忆类别，例如**规范类**（团队编码规范、约定俗成的写法）、**人格类**（智能体自身的身份设定与表达风格）、**项目类**（当前项目的背景、决策与阶段性目标）等，让记忆的检索和注入更有针对性——这是值得投入的下一步，目前尚未实现。

<svg width="800" height="450" viewBox="0 0 800 450" xmlns="http://www.w3.org/2000/svg" font-family="'PingFang SC','Microsoft YaHei','Helvetica Neue',Arial,sans-serif">
  <defs>
    <marker id="arrow6" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
      <path d="M0,0 L10,5 L0,10 z" fill="#38BDF8"/>
    </marker>
  </defs>
  <rect width="800" height="450" rx="20" fill="#0B1220" stroke="#1E293B" stroke-width="1"/>
  <text x="48" y="34" font-size="13" letter-spacing="2" fill="#F0803C" font-weight="700">06 · Drift Script</text>
  <text x="48" y="62" font-size="24" fill="#F8FAFC" font-weight="700">为 Agent 工作流定制的脚本语言</text>

  <g>
    <rect x="200" y="88" width="400" height="46" rx="8" fill="#111827" stroke="#334155"/>
    <text x="400" y="117" font-size="13" fill="#F8FAFC" text-anchor="middle" font-weight="700">语法解析 · Parser → HIR（drift-script）</text>
  </g>
  <line x1="400" y1="134" x2="400" y2="156" stroke="#38BDF8" stroke-width="2" marker-end="url(#arrow6)"/>

  <g>
    <rect x="200" y="160" width="400" height="46" rx="8" fill="#1E1B10" stroke="#F0803C"/>
    <text x="400" y="189" font-size="13" fill="#F8FAFC" text-anchor="middle" font-weight="700">虚拟机 / 解释器（VM · Interpreter）</text>
  </g>
  <line x1="400" y1="206" x2="400" y2="228" stroke="#38BDF8" stroke-width="2" marker-end="url(#arrow6)"/>

  <g>
    <rect x="70" y="232" width="300" height="52" rx="8" fill="#111827" stroke="#334155"/>
    <text x="220" y="254" font-size="12" fill="#F8FAFC" text-anchor="middle" font-weight="700">标准库绑定（drift-script-stdlib）</text>
    <text x="220" y="272" font-size="11" fill="#94A3B8" text-anchor="middle">fs · shell · http · json · log · console</text>

    <rect x="430" y="232" width="300" height="52" rx="8" fill="#111827" stroke="#334155"/>
    <text x="580" y="254" font-size="12" fill="#F8FAFC" text-anchor="middle" font-weight="700">AI 绑定（drift-script-ai）</text>
    <text x="580" y="272" font-size="11" fill="#94A3B8" text-anchor="middle">ACP · MCP · LLM · Workflow · Memory</text>
  </g>

  <line x1="220" y1="284" x2="220" y2="306" stroke="#38BDF8" stroke-width="2" marker-end="url(#arrow6)"/>
  <line x1="580" y1="284" x2="580" y2="306" stroke="#38BDF8" stroke-width="2" marker-end="url(#arrow6)"/>

  <g>
    <rect x="200" y="310" width="400" height="46" rx="8" fill="#1E1418" stroke="#F87171"/>
    <text x="400" y="339" font-size="13" fill="#F8FAFC" text-anchor="middle" font-weight="700">Ed25519 脚本签名与验签（drift-script-signing）</text>
  </g>
  <line x1="400" y1="356" x2="400" y2="378" stroke="#38BDF8" stroke-width="2" marker-end="url(#arrow6)"/>

  <g>
    <rect x="200" y="382" width="400" height="42" rx="8" fill="#0F1F17" stroke="#1F3F2C"/>
    <text x="400" y="408" font-size="13" fill="#F8FAFC" text-anchor="middle" font-weight="700">编辑器智能提示（drift-lsp）</text>
  </g>
</svg>

## 六、核心能力四：为开发者打磨的交互式终端体验

ACP Server 只是 Drift 的一面。直接在终端里敲 `drift`，你会进入一个专为开发者打磨的**交互式 Chat 模式**：

- 自动检测终端是否支持颜色（并尊重 `NO_COLOR` / `TERM=dumb`），思考、工具调用、成功、失败各自有清晰的配色。
- `/help` 会列出当前可用的全部命令，且 ACP 模式与终端 Chat 模式共享同一套命令定义，行为完全一致。
- `/recent`、`/mark`、`/unmark` 提供**手动的历史消息管理**：`/recent` 列出最近的消息预览，`/mark` 把重要的消息标记为「不可压缩」防止被自动摘要精简掉，`/unmark` 再解除标记。这管的是当前会话里「哪些历史消息值得完整保留」，和上一节 Drift Script 里的 `memory.*`（跨会话的结构化长期记忆）是两套分工明确、互不重合的机制。
- `!<command>` 可以直接跑一条 shell 命令，子进程运行在独立的进程组里；按下 `Ctrl-C` 只会精确终止这条正在执行的命令，命令结束后再按则什么都不做——不会误杀整个 Drift 进程，也不会有「按几次才能杀掉」的不确定性。
- 会话可以通过 `--session` / `--cwd` 续接，配合项目里的 `mcp.yaml` 自动连接你配置好的 MCP 工具。

<svg width="800" height="450" viewBox="0 0 800 450" xmlns="http://www.w3.org/2000/svg" font-family="'SF Mono','JetBrains Mono','Menlo',monospace">
  <rect width="800" height="450" rx="20" fill="#0B1220" stroke="#1E293B" stroke-width="1"/>
  <text x="48" y="34" font-size="13" letter-spacing="2" fill="#F0803C" font-family="'PingFang SC','Microsoft YaHei',sans-serif" font-weight="700">07 · 终端体验</text>
  <text x="48" y="62" font-size="24" fill="#F8FAFC" font-family="'PingFang SC','Microsoft YaHei',sans-serif" font-weight="700">像聊天一样使用 Drift</text>

  <!-- terminal window -->
  <rect x="48" y="86" width="704" height="320" rx="12" fill="#0D1117" stroke="#30363D"/>
  <rect x="48" y="86" width="704" height="30" rx="12" fill="#161B22"/>
  <circle cx="70" cy="101" r="6" fill="#F87171"/>
  <circle cx="90" cy="101" r="6" fill="#FBBF24"/>
  <circle cx="110" cy="101" r="6" fill="#4ADE80"/>
  <text x="400" y="106" font-size="11" fill="#8B949E" text-anchor="middle">drift — chat</text>

  <g font-size="14">
    <text x="66" y="146" fill="#4ADE80">&gt;</text>
    <text x="86" y="146" fill="#E6EDF3">/help</text>

    <text x="66" y="170" fill="#8B949E">Available commands:</text>
    <text x="86" y="192" fill="#8B949E">/compact — Summarize older messages to free up context.</text>
    <text x="86" y="212" fill="#8B949E">/help    — List the available commands.</text>

    <text x="66" y="244" fill="#4ADE80">&gt;</text>
    <text x="86" y="244" fill="#38BDF8">!ls src</text>
    <text x="86" y="266" fill="#E6EDF3">chat.rs  main.rs  acp_server.rs  slash.rs</text>

    <text x="86" y="292" fill="#4ADE80">✅ command completed</text>

    <text x="66" y="324" fill="#4ADE80">&gt;</text>
    <text x="86" y="324" fill="#38BDF8">!sleep 30</text>
    <text x="86" y="346" fill="#FBBF24">^C killing command</text>
    <text x="86" y="368" fill="#8B949E">（第二次 Ctrl-C：无运行中命令，不执行任何动作）</text>
  </g>

  <text x="752" y="430" font-size="13" fill="#475569" text-anchor="end" font-family="'PingFang SC','Microsoft YaHei',sans-serif">DRIFT</text>
</svg>

## 结语：单二进制、跨平台、MIT 协议，欢迎共建

Drift 目前仍处在早期、快速迭代的阶段（`0.1.0`），但它的取舍从一开始就很明确：**用编译型语言换启动速度和分发体验，用协议原生换生态兼容性，用可组合的构件换灵活性**。项目基于 MIT 协议开源，CI 中已经加入了每日 nightly 构建，会持续产出 Linux（x86_64 / aarch64）的 `.deb` 安装包，方便社区直接下载安装、追踪最新进展。

如果你正在寻找一个「不需要先装一套运行时」的 Agent，或者想要一个能被同一份 ACP 协议接入到任意客户端的 Agent 内核，欢迎从下面这几步开始：

<svg width="800" height="450" viewBox="0 0 800 450" xmlns="http://www.w3.org/2000/svg" font-family="'PingFang SC','Microsoft YaHei','Helvetica Neue',Arial,sans-serif">
  <defs>
    <marker id="arrow8" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
      <path d="M0,0 L10,5 L0,10 z" fill="#38BDF8"/>
    </marker>
  </defs>
  <rect width="800" height="450" rx="20" fill="#0B1220" stroke="#1E293B" stroke-width="1"/>
  <text x="48" y="34" font-size="13" letter-spacing="2" fill="#F0803C" font-weight="700">08 · 开始使用</text>
  <text x="48" y="62" font-size="24" fill="#F8FAFC" font-weight="700">三步接入 Drift</text>

  <g>
    <circle cx="100" cy="140" r="26" fill="#1E1B10" stroke="#F0803C" stroke-width="2"/>
    <text x="100" y="147" font-size="18" fill="#F0803C" text-anchor="middle" font-weight="700">1</text>
    <text x="100" y="188" font-size="13" fill="#F8FAFC" text-anchor="middle" font-weight="700">获取二进制</text>
    <text x="100" y="208" font-size="11" fill="#94A3B8" text-anchor="middle">cargo build --release</text>
    <text x="100" y="224" font-size="11" fill="#94A3B8" text-anchor="middle">或下载 nightly .deb</text>
  </g>

  <line x1="140" y1="140" x2="230" y2="140" stroke="#38BDF8" stroke-width="2.5" marker-end="url(#arrow8)"/>

  <g>
    <circle cx="270" cy="140" r="26" fill="#111827" stroke="#38BDF8" stroke-width="2"/>
    <text x="270" y="147" font-size="18" fill="#38BDF8" text-anchor="middle" font-weight="700">2</text>
    <text x="270" y="188" font-size="13" fill="#F8FAFC" text-anchor="middle" font-weight="700">接入或直接对话</text>
    <text x="270" y="208" font-size="11" fill="#94A3B8" text-anchor="middle">drift serve 接入 IDE</text>
    <text x="270" y="224" font-size="11" fill="#94A3B8" text-anchor="middle">或直接运行 drift 进入 Chat</text>
  </g>

  <line x1="310" y1="140" x2="400" y2="140" stroke="#38BDF8" stroke-width="2.5" marker-end="url(#arrow8)"/>

  <g>
    <circle cx="440" cy="140" r="26" fill="#0F1F17" stroke="#4ADE80" stroke-width="2"/>
    <text x="440" y="147" font-size="18" fill="#4ADE80" text-anchor="middle" font-weight="700">3</text>
    <text x="440" y="188" font-size="13" fill="#F8FAFC" text-anchor="middle" font-weight="700">定制你的工作流</text>
    <text x="440" y="208" font-size="11" fill="#94A3B8" text-anchor="middle">写 loops/*.yaml</text>
    <text x="440" y="224" font-size="11" fill="#94A3B8" text-anchor="middle">或用 Drift Script 编排</text>
  </g>

  <rect x="48" y="270" width="704" height="110" rx="12" fill="#111827" stroke="#1F2937"/>
  <text x="400" y="304" font-size="14" fill="#F8FAFC" text-anchor="middle" font-weight="700">MIT 协议 · 纯 Rust · ACP 原生 · 70+ 模型供应商</text>
  <text x="400" y="330" font-size="12" fill="#94A3B8" text-anchor="middle">可组合的工具、循环与脚本，是同一套权限与会话体系上的不同表达方式</text>
  <text x="400" y="354" font-size="12" fill="#94A3B8" text-anchor="middle">早期阶段，欢迎 Issue / PR 与社区共建</text>

  <text x="752" y="430" font-size="13" fill="#475569" text-anchor="end">DRIFT</text>
</svg>
