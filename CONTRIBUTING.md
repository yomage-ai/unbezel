# 参与 Unbezel

感谢您参与 Unbezel！在提交 Pull Request 之前，请先阅读以下约定：

## 1. 许可与贡献者协议（CLA）

- Unbezel 开源仓库代码采用 [MPL-2.0](LICENSE) 发布，由 **Shanghai Yomage Intelligent Technology Co., Ltd.** 维护。
- **外部贡献者需签署 CLA**：首次提交 Pull Request 时，请阅读 [Unbezel 贡献者许可协议（CLA）](CLA.md)，并在 PR 评论区回复以下完整语句完成签署：
  ```text
  I have read the CLA Document and I hereby sign the CLA
  ```
- 您保留原创代码的著作权，同时按 [CLA.md](CLA.md) 授予公司开源再分发、商业双授权及专利许可。
- 涉及核心引擎、协议或架构变更的大型贡献，建议先开 Issue 与维护者沟通方案。

## 2. 品牌素材与第三方依赖

- 涉及 Leap 品牌素材的贡献请先与维护者确认权利和使用范围，见 [品牌政策](TRADEMARK.md) 与 [品牌素材许可](assets/brand/BRAND-LICENSE.txt)。
- 请勿提交来源不明或无权再分发的代码或素材；如引入第三方内容，请在 PR 中注明来源、许可证及需要保留的声明（参见 [第三方许可核对](THIRD_PARTY_NOTICES.md)）。

## 3. 安全漏洞披露

- 请勿通过公开 Issue 或 PR 提交未修复的安全漏洞，请按 [安全政策](SECURITY.md) 使用私密报告渠道。

## 4. 开发规范与验证

- 请在 PR 中说明修改目的、影响平台和验证方式。
- 项目工程约定、不变量门禁与提交前检查脚本（`scripts/gate.sh` / `scripts/gate.ps1`）见 [AGENTS.md](AGENTS.md)。
