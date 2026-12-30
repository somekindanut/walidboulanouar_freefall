import Foundation
import Testing
@testable import FreefallCore

@Suite struct LocalizationTests {
    @Test func systemLanguageIsRespectedExceptInSampleRenderers() {
        let args = ["Freefall", "--ui-language", "zh-Hans"]
        #expect(L10n.language(preferred: ["en", "zh-Hans"], arguments: args) == "en")
        #expect(L10n.language(preferred: ["zh-Hans", "en"], arguments: []) == "zh-Hans")
        #expect(L10n.language(preferred: [], arguments: []) == "en")
        #expect(L10n.language(preferred: ["fr"], arguments: []) == "en")
        #expect(L10n.language(preferred: [], arguments: args + ["--shot", "popover"]) == "zh-Hans")
        #expect(L10n.language(preferred: [], arguments: args + ["--render-onboarding", "out"]) == "zh-Hans")
        #expect(L10n.language(preferred: ["zh-Hans"], arguments: ["--shot", "history", "--ui-language", "en"]) == "en")
        #expect(L10n.language(preferred: ["zh-Hans"], arguments: ["--shot", "history", "--ui-language"]) == "zh-Hans")
        #expect(L10n.text("Settings") == "Settings")  // swift test has no app localization
    }

    @Test func translatedKeysHaveEnglishFallbacks() {
        #expect(L10n.render("Settings", language: "zh-Hans") == "设置")
        #expect(L10n.render("Done", key: "status.done", language: "zh-Hans") == "已完成")
        #expect(L10n.render("Done", key: "status.done", language: "en") == "Done")
        #expect(L10n.render("History", language: "fr") == "History")
        let name = "%1$@/资料"
        #expect(L10n.render("Untranslated \(name)", language: "zh-Hans") == "Untranslated %1$@/资料")
    }

    @Test func substitutionsAreReorderedOnceAndRemainLiteral() {
        let model = "test %2$@ 100% 😃"
        let provider = "%1$@ %s"
        let message: L10n.Message = "Model: \(model) via \(provider)."
        #expect(L10n.render(message, language: "zh-Hans") == "使用 \(provider) 提供的 \(model) 模型。")
        #expect(L10n.render(message, language: "en") == "Model: \(model) via \(provider).")
        #expect(L10n.interpolate(message, translation: "%2$@ → %1$@") == "\(provider) → \(model)")
    }

    @Test func damagedTemplatesKeepTheWholeEnglishMessage() {
        let source = "a", destination = "b"
        let message: L10n.Message = "Move \(source) to \(destination)"
        for format in ["", "Move", "%1$@", "%1$@ %1$@ %2$@", "%1$@ %2$@ %0$@", "%3$@ %2$@ %1$@", "%1$@ %@"] {
            #expect(L10n.interpolate(message, translation: format) == "Move a to b")
        }
        #expect(L10n.interpolate("Clear", translation: "%1$@") == "Clear")
    }

    @Test func freeFormApprovalsAndTargetsAreNotCatalogKeys() {
        let prompt = "This task will send a reply. Allow Freefall to do it?"
        #expect(L10n.confirmation(prompt, language: "zh-Hans") == "此任务将发送回复，允许 Freefall 执行吗？")
        for target in ["Settings", "History", "Send", "This task will send “History” to %1$@.", prompt + " Report.pdf"] {
            #expect(L10n.confirmation(target, language: "zh-Hans") == target)
        }
    }

    @Test func staleGrantInstructionsCoverEachSystemSettingsPage() {
        for v in [OperatingSystemVersion(majorVersion: 26, minorVersion: 6, patchVersion: 2),
                  OperatingSystemVersion(majorVersion: 27, minorVersion: 2, patchVersion: 0),
                  OperatingSystemVersion(majorVersion: 27, minorVersion: 3, patchVersion: 0)] {
            for (screen, control) in [(true, false), (false, true), (false, false)] {
                let p = InputReadiness.Permissions(screenRecording: screen, accessibility: control, microphone: .notAsked)
                let page = ControlPermission.page(v)
                guard let note = InputReadiness.staleGrantNote(p, page: page) else {
                    Issue.record("Missing stale grant instructions")
                    continue
                }
                let words = L10n.render(.init(stringLiteral: note), language: "zh-Hans")
                #expect(words.contains("旧版") && words.contains("Freefall") && words.contains("加号"))
                for problem in InputReadiness.problems(p, for: .typed, controlName: ControlPermission.name(v), page: page) {
                    for source in [problem.short, problem.full] {
                        #expect(L10n.render(.init(stringLiteral: source), language: "zh-Hans") != source, "\(source)")
                    }
                }
            }
        }
    }

    @Test func updateWarningStillNamesVerificationAndEveryPermission() {
        let original = UpdateInstall.adhocNote
        let message = L10n.Message(stringLiteral: original)
        #expect(L10n.render(message, language: "en") == original)
        let localized = L10n.render(message, language: "zh-Hans")
        for term in ["未经 Apple 公证", "更新清单的签名", "SHA-256", "重新授予", "屏幕录制", "辅助功能", "麦克风"] {
            #expect(localized.contains(term))
        }
    }
}
