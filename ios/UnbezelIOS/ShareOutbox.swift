import Foundation

/// Hand-off between the share extension and the app, inside their shared App Group container.
///
/// The extension cannot run the engine, so it only stores what was shared and for which table.
/// The app publishes it the next time it is active. This file is compiled into both targets.
struct ShareOutbox {
    struct Table: Codable, Equatable, Identifiable {
        let id: String
        let title: String
    }

    struct Tables: Codable, Equatable {
        var active: String
        var items: [Table]
    }

    struct Request: Codable {
        let circle: String
        let text: String?
        let files: [String]
    }

    struct Entry {
        let directory: URL
        let request: Request
        var files: [URL] { request.files.map(directory.appendingPathComponent) }
    }

    private static let requestName = "request.json"
    private let root: URL

    /// Nil when the App Group is missing from the signature, for example in unsigned builds.
    init?() {
        guard let group = Bundle.main.object(forInfoDictionaryKey: "UnbezelAppGroup") as? String,
              let container = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: group)
        else { return nil }
        root = container.appendingPathComponent("Share", isDirectory: true)
    }

    private var tablesFile: URL { root.appendingPathComponent("tables.json") }
    private var outbox: URL { root.appendingPathComponent("Outbox", isDirectory: true) }

    func readTables() -> Tables? {
        guard let data = try? Data(contentsOf: tablesFile) else { return nil }
        return try? JSONDecoder().decode(Tables.self, from: data)
    }

    func writeTables(_ tables: Tables) throws {
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        try JSONEncoder().encode(tables).write(to: tablesFile, options: .atomic)
    }

    /// A folder for one share. It stays invisible to `pending` until `commit` writes the request.
    func makeEntryDirectory() throws -> URL {
        let directory = outbox.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory
    }

    func commit(_ request: Request, in directory: URL) throws {
        let data = try JSONEncoder().encode(request)
        try data.write(to: directory.appendingPathComponent(Self.requestName), options: .atomic)
    }

    func remove(_ directory: URL) {
        try? FileManager.default.removeItem(at: directory)
    }

    /// Completed shares, oldest first. Folders abandoned by a killed extension are cleared.
    func pending() -> [Entry] {
        let keys: Set<URLResourceKey> = [.creationDateKey]
        let directories = (try? FileManager.default.contentsOfDirectory(
            at: outbox,
            includingPropertiesForKeys: Array(keys)
        )) ?? []
        let dated = directories.map { url in
            (url, (try? url.resourceValues(forKeys: keys))?.creationDate ?? .distantPast)
        }
        return dated.sorted { $0.1 < $1.1 }.compactMap { directory, created in
            if let data = try? Data(contentsOf: directory.appendingPathComponent(Self.requestName)),
               let request = try? JSONDecoder().decode(Request.self, from: data) {
                return Entry(directory: directory, request: request)
            }
            if created < Date(timeIntervalSinceNow: -86_400) { remove(directory) }
            return nil
        }
    }
}

/// Names that every platform accepts and that stay unique within one card, ignoring case.
struct UniqueFileNames {
    private var taken: Set<String> = []

    mutating func next(_ raw: String?) -> String {
        let forbidden = CharacterSet(charactersIn: "\\/:*?\"<>|").union(.controlCharacters)
        var clean = (raw ?? "").components(separatedBy: forbidden).joined(separator: "_")
            .trimmingCharacters(in: .whitespaces)
        while clean.hasSuffix(".") { clean.removeLast() }
        if clean.isEmpty { clean = "file" }
        let ext = (clean as NSString).pathExtension
        let stem = (clean as NSString).deletingPathExtension
        var name = clean
        var number = 1
        while !taken.insert(name.lowercased()).inserted {
            name = "\(stem) (\(number))" + (ext.isEmpty ? "" : ".\(ext)")
            number += 1
        }
        return name
    }
}
