// swift make-scans.swift /path/to/scan-fixtures.pdf
import CoreGraphics
import CoreText
import Foundation

let destination = URL(fileURLWithPath: CommandLine.arguments[1])
let width = 1400
let height = 900
let font = CTFontCreateWithName("Helvetica" as CFString, 42, nil)
let fullPage = CGRect(x: 0, y: 0, width: width, height: height)
var bounds = fullPage
let pdf = CGContext(destination as CFURL, mediaBox: &bounds, nil)!

func write(_ line: String, on ctx: CGContext, x: Int, y: Int, gray: CGFloat) {
    let text = NSAttributedString(string: line, attributes: [
        NSAttributedString.Key(kCTFontAttributeName as String): font,
        NSAttributedString.Key(kCTForegroundColorAttributeName as String): CGColor(gray: gray, alpha: 1),
    ])
    ctx.textPosition = CGPoint(x: x, y: y)
    CTLineDraw(CTLineCreateWithAttributedString(text), ctx)
}

func raster(_ columns: [[String]], gray: CGFloat, rotated: Bool) -> CGImage {
    let ctx = CGContext(data: nil, width: width, height: height, bitsPerComponent: 8,
                        bytesPerRow: 0, space: CGColorSpaceCreateDeviceGray(),
                        bitmapInfo: CGImageAlphaInfo.none.rawValue)!
    ctx.setFillColor(gray: 1, alpha: 1)
    ctx.fill(fullPage)
    if rotated {
        ctx.translateBy(x: CGFloat(width), y: 0)
        ctx.rotate(by: .pi / 2)
        ctx.translateBy(x: 0, y: -640)
    }
    for (column, lines) in columns.enumerated() {
        for (row, line) in lines.enumerated() {
            write(line, on: ctx, x: 90 + column * 700, y: 760 - row * 66, gray: gray)
        }
    }
    return ctx.makeImage()!
}

func page(_ columns: [[String]], gray: CGFloat = 0, rotated: Bool = false, native: Bool = false) {
    pdf.beginPDFPage(nil)
    pdf.draw(raster(columns, gray: gray, rotated: rotated), in: fullPage)
    if native {
        write("This line is already in the PDF", on: pdf, x: 90, y: 120, gray: 0)
    }
    pdf.endPDFPage()
}

page([["Fünf grüne Körbe", "Für die Mühle", "Betrag 8732 Euro"]])
page([["Çığlık ve ışık", "Küçük gölün suyu", "Yıllık aidat 2436 lira"]])
page([["The alder lantern", "An unusual receipt", "The balance is 7352 coins"]])
page([["Μια πράσινη λάμπα", "Ο λογαριασμός είναι", "4827 δραχμές"]])
page([["Birch valley", "Western ridge", "Number 1254"],
      ["Maple river", "Eastern shore", "Number 9276"]])
page([["Rotated lantern", "Reference 3107"]], rotated: true)
page([["Faint pencil", "Order number 4502"]], gray: 0.78)
page([])
page([["Do not recognise 9538"]], native: true)
pdf.closePDF()
