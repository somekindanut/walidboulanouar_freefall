import Foundation
import FreefallCore

/// Format only at the view boundary. History and Copy Log use the original
/// redaction markers, and neither reconstructs text from the command line.
extension Step {
    var localizedStatus: String {
        guard L10n.isChinese else { return status.rawValue }
        switch status {
        case .active: return L10n.text("In progress")
        case .done: return L10n.text("Completed")
        case .waiting: return L10n.text("Waiting")
        case .todo: return L10n.text("To do")
        case .failed: return L10n.text("Failed")
        }
    }

    var localizedText: String { displayText(language: L10n.language) }

    func displayText(language: String) -> String {
        guard language != "en" else { return text }
        // The content of a done command is the model's own answer. A
        // quoted word can itself be a stock label such as "Done".
        if ok, case .done(let answer)? = CommandParser.parse(line)?.command, !answer.isEmpty { return text }
        func translated(_ message: L10n.Message, key: String? = nil) -> String {
            L10n.render(message, key: key, language: language)
        }
        if !ok {
            if text.hasPrefix("Not sent: ") { return translated("Not sent: \(text.dropFirst(10))") }
            if text.hasPrefix("Failed: ") { return translated("Failed: \(text.dropFirst(8))") }
            return text == "Failed" || text == "Not sent" ? translated(.init(stringLiteral: text)) : text
        }
        func stepDescription(_ body: String) -> String {
            switch body {
            case "Clicked", "Double-clicked", "Scrolled", "Dragged", "Moved", "Looked closer",
                 "Pressed", "Focused", "Pointed", "Cleared the drawings", "Clicked the search field",
                 "Press Search", "Pressed Search", "Typed into the field", "Confirmed one result":
                return translated(.init(stringLiteral: body))
            case "Done": return translated("Done", key: "status.done")
            default: break
            }
            if body.hasPrefix("Typed ") {
                let value = body.dropFirst("Typed ".count)
                let words = value.split(separator: " ")
                if words.count == 2, words[0].allSatisfy(\.isNumber) {
                    if words[1] == "chars" { return translated("Typed \(words[0]) chars") }
                    if words[1] == "char" { return translated("Typed \(words[0]) char") }
                }
                return translated("Typed \(value)")
            }
            if body.hasPrefix("Pressed ") { return translated("Pressed \(body.dropFirst(8))") }
            if body.hasPrefix("Opened ") { return translated("Opened \(body.dropFirst(7))") }
            if body.hasPrefix("Said ") { return translated("Said \(body.dropFirst(5))") }
            if body.hasPrefix("Pointed at ") { return translated("Pointed at \(body.dropFirst(11))") }
            if body.hasPrefix("Waited ") { return translated("Waited \(body.dropFirst(7))") }
            if body.hasPrefix("Heard ") { return translated("Heard \(body.dropFirst(6))") }
            return body
        }

        let suffix = " (not confirmed)"
        if text.hasSuffix(suffix) {
            return translated("\(stepDescription(String(text.dropLast(suffix.count)))) (not confirmed)")
        }
        return stepDescription(text)
    }
}
