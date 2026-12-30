import Foundation
import PackagePlugin

/// Freefall also ships a standalone executable built with Command Line Tools,
/// which do not include Xcode's string catalog compiler.
@main struct MacStringCatalog: BuildToolPlugin {
    func createBuildCommands(context: PluginContext, target: Target) throws -> [Command] {
        let catalog = context.package.directoryURL.appendingPathComponent("Resources/Localizable.xcstrings")
        let table = context.pluginWorkDirectoryURL.appendingPathComponent("MacStrings.swift")
        return [.buildCommand(
            displayName: "Compile macOS interface translations",
            executable: try context.tool(named: "CompileMacStrings").url,
            arguments: [catalog.path, table.path],
            inputFiles: [catalog], outputFiles: [table]
        )]
    }
}
