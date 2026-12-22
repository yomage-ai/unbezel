import CoreTransferable
import Foundation
import ImageIO
import PhotosUI
import SwiftUI
import UniformTypeIdentifiers

/// A photo or video from the system picker, kept as a file so large videos never load into memory.
struct PickedMedia: Transferable {
    let url: URL

    static var transferRepresentation: some TransferRepresentation {
        FileRepresentation(importedContentType: .movie) { try PickedMedia(copying: $0.file) }
        FileRepresentation(importedContentType: .image) { try PickedMedia(copying: $0.file) }
    }

    /// The received file disappears when the import returns.
    private init(copying source: URL) throws {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("UnbezelPicked", isDirectory: true)
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        url = directory.appendingPathComponent(source.lastPathComponent)
        try FileManager.default.copyItem(at: source, to: url)
    }
}

enum TableStaging {
    static var root: URL {
        FileManager.default.temporaryDirectory.appendingPathComponent("UnbezelTable", isDirectory: true)
    }

    static func copy(_ sources: [URL], into directory: URL) throws -> [URL] {
        var names = UniqueFileNames()
        return try sources.map { source in
            let access = source.startAccessingSecurityScopedResource()
            defer { if access { source.stopAccessingSecurityScopedResource() } }
            let target = directory.appendingPathComponent(names.next(source.lastPathComponent))
            try FileManager.default.copyItem(at: source, to: target)
            return target
        }
    }

    static func move(_ sources: [URL], into directory: URL) throws -> [URL] {
        var names = UniqueFileNames()
        return try sources.map { source in
            let target = directory.appendingPathComponent(names.next(source.lastPathComponent))
            try FileManager.default.moveItem(at: source, to: target)
            return target
        }
    }

    static func load(_ items: [PhotosPickerItem], into directory: URL) async throws -> [URL] {
        var picked: [URL] = []
        defer {
            for url in picked { try? FileManager.default.removeItem(at: url.deletingLastPathComponent()) }
        }
        for item in items {
            guard let media = try await item.loadTransferable(type: PickedMedia.self) else {
                throw CocoaError(.fileReadUnknown)
            }
            picked.append(media.url)
        }
        return try move(picked, into: directory)
    }

    /// Peers accept previews up to 192 pixels, so the first picture is reduced below that.
    static func previewFields(for files: [URL]) -> [String: Any] {
        guard let image = files.lazy.compactMap({ ImageFiles.decode($0, maxSide: 176) }).first else { return [:] }
        let width = image.width, height = image.height
        var pixels = Data(count: width * height * 4)
        pixels.withUnsafeMutableBytes { raw in
            let context = CGContext(
                data: raw.baseAddress,
                width: width,
                height: height,
                bitsPerComponent: 8,
                bytesPerRow: width * 4,
                space: CGColorSpaceCreateDeviceRGB(),
                bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
            )
            context?.draw(image, in: CGRect(x: 0, y: 0, width: width, height: height))
        }
        return ["rgba": pixels.base64EncodedString(), "width": width, "height": height]
    }
}

enum ImageFiles {
    static func isImage(_ url: URL) -> Bool {
        UTType(filenameExtension: url.pathExtension)?.conforms(to: .image) == true
    }

    /// Decodes with the longest side at most `maxSide`. Call off the main thread.
    static func decode(_ url: URL, maxSide: Int) -> CGImage? {
        guard isImage(url), let source = CGImageSourceCreateWithURL(url as CFURL, nil) else { return nil }
        let options: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: maxSide,
        ]
        return CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary)
    }
}
