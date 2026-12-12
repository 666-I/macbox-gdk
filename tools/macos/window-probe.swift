import CoreGraphics
import Foundation
import ImageIO

func largestWindow(owner: String) -> CGWindowID? {
    let windows = CGWindowListCopyWindowInfo(.optionAll, kCGNullWindowID) as? [[String: Any]] ?? []
    var largest: CGWindowID?
    var largestArea: CGFloat = 0
    for window in windows {
        guard let name = window[kCGWindowOwnerName as String] as? String,
              name.range(of: owner, options: .caseInsensitive) != nil,
              let id = window[kCGWindowNumber as String] as? CGWindowID,
              let bounds = window[kCGWindowBounds as String] as? [String: Any],
              let rect = CGRect(dictionaryRepresentation: bounds as CFDictionary) else { continue }
        let area = rect.width * rect.height
        if area > largestArea {
            largest = id
            largestArea = area
        }
    }
    return largest
}

func luma(_ path: String) -> [Double]? {
    let width = 64
    let height = 36
    guard let source = CGImageSourceCreateWithURL(URL(fileURLWithPath: path) as CFURL, nil),
          let image = CGImageSourceCreateImageAtIndex(source, 0, nil),
          let colorSpace = CGColorSpace(name: CGColorSpace.sRGB),
          let context = CGContext(data: nil, width: width, height: height, bitsPerComponent: 8,
                                  bytesPerRow: width * 4, space: colorSpace,
                                  bitmapInfo: CGBitmapInfo.byteOrder32Big.rawValue |
                                      CGImageAlphaInfo.noneSkipLast.rawValue),
          let pixels = context.data?.assumingMemoryBound(to: UInt8.self) else { return nil }
    context.interpolationQuality = .high
    let rect = CGRect(x: 0, y: 0, width: width, height: height)
    context.clear(rect)
    context.draw(image, in: rect)
    return (0..<(width * height)).map { index in
        let red = Double(pixels[index * 4])
        let green = Double(pixels[index * 4 + 1])
        let blue = Double(pixels[index * 4 + 2])
        return 0.2126 * red + 0.7152 * green + 0.0722 * blue
    }
}

func fail(_ message: String, status: Int32 = 1) -> Never {
    FileHandle.standardError.write(Data("window-probe: \(message)\n".utf8))
    exit(status)
}

let args = CommandLine.arguments
switch Array(args.dropFirst()) {
case let parts where parts.count == 2 && parts[0] == "find" && !parts[1].isEmpty:
    guard let id = largestWindow(owner: parts[1]) else { fail("no matching window") }
    print(id)
case let parts where parts.count == 3 && parts[0] == "diff":
    guard let first = luma(parts[1]), let second = luma(parts[2]) else { fail("cannot read image") }
    let total = zip(first, second).reduce(0.0) { $0 + abs($1.0 - $1.1) }
    print(total / Double(first.count))
default:
    fail("usage: window-probe find <owner-substring> | diff <a.png> <b.png>", status: 2)
}
