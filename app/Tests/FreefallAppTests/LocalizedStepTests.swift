import Foundation
import Testing
@testable import FreefallApp

@Suite struct LocalizedStepTests {
    @Test func onlyTheDisplayedLengthIsTranslated() throws {
        let line = #"type "example""#
        let live = Step(id: "1", line: line, text: Step.words(for: line), status: .done)
        let saved = live.persisted
        #expect(live.displayText(language: "zh-Hans") == "已输入 \"example\"")
        #expect(saved.displayText(language: "zh-Hans") == "已输入 7 个字符")
        #expect(saved.displayText(language: "en") == "Typed 7 chars")
        #expect(saved.persisted == saved)
        #expect(!Step.copyLog([saved]).contains("example"))
        #expect(saved.line == "type [typed 7 chars]")
        let bytes = try JSONEncoder().encode(saved)
        #expect(!String(decoding: bytes, as: UTF8.self).contains("example"))
    }

    @Test func theModelAnswerIsNotTranslatedEvenIfItLooksLikeAStatus() {
        for answer in ["Clicked", "Done", "Pressed return", "Typed 7 chars", "Settings", "Opened %1$@"] {
            let line = "done \"\(answer)\""
            let step = Step(id: "1", line: line, text: Step.words(for: line), status: .done)
            #expect(step.displayText(language: "zh-Hans") == answer)
        }
    }

    @Test func refusalAndUnconfirmedMarkersStayVisible() {
        let refused = Step(id: "1", line: "click 1 2", text: "Not sent: target %1$@", status: .failed, ok: false)
        #expect(refused.displayText(language: "zh-Hans") == "未发送，target %1$@")
        let click = Step(id: "2", line: "click 1 2", text: "Clicked (not confirmed)", status: .done)
        #expect(click.displayText(language: "zh-Hans") == "已点击（未确认）")
        #expect(click.displayText(language: "en") == click.text)
    }
}
