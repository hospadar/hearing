import SwiftUI

/// Horizontal level meter from -60 dBFS (empty) to 0 dBFS (full).
/// Shows RMS as the solid bar and peak as a thin marker.
struct MeterBar: View {
    var peakDb: Float
    var rmsDb: Float? = nil
    var label: String

    private static let range: ClosedRange<Float> = -60...0

    private static func fraction(_ db: Float) -> CGFloat {
        let clamped = min(max(db, range.lowerBound), range.upperBound)
        return CGFloat((clamped - range.lowerBound) / (range.upperBound - range.lowerBound))
    }

    private var color: Color {
        peakDb > -3 ? .red : peakDb > -12 ? .orange : .green
    }

    var body: some View {
        GeometryReader { geo in
            let width = geo.size.width
            ZStack(alignment: .leading) {
                RoundedRectangle(cornerRadius: 4).fill(Color.secondary.opacity(0.2))
                RoundedRectangle(cornerRadius: 4)
                    .fill(color.opacity(0.85))
                    .frame(width: width * Self.fraction(rmsDb ?? peakDb))
                Rectangle()
                    .fill(color)
                    .frame(width: 3)
                    .offset(x: max(width * Self.fraction(peakDb) - 3, 0))
            }
        }
        .frame(height: 16)
        .accessibilityElement()
        .accessibilityLabel(label)
        .accessibilityValue(peakDb <= Self.range.lowerBound ? "silent" : "peak \(Int(peakDb.rounded())) dB")
    }
}

/// A label on the left and a value on the right, wrapping cleanly at large text sizes.
struct ValueRow: View {
    var title: String
    var value: String

    var body: some View {
        ViewThatFits(in: .horizontal) {
            HStack {
                Text(title)
                Spacer()
                Text(value).foregroundStyle(.secondary).multilineTextAlignment(.trailing)
            }
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                Text(value).foregroundStyle(.secondary)
            }
        }
        .monospacedDigit()
        .accessibilityElement(children: .combine)
    }
}

/// A dB slider with its value shown above it.
struct GainSlider: View {
    var title: String
    var value: Float
    var range: ClosedRange<Float>
    var onChange: (Float) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Text(title)
                Spacer()
                Text(String(format: "%+.0f dB", value)).monospacedDigit().foregroundStyle(.secondary)
            }
            Slider(
                value: Binding(get: { value }, set: { onChange($0.rounded()) }),
                in: range,
                step: 1
            )
            .accessibilityLabel(title)
            .accessibilityValue(String(format: "%.0f decibels", value))
        }
    }
}

/// Coloured callout for safety and error messages.
struct Callout: View {
    var text: String
    var systemImage = "exclamationmark.triangle.fill"
    var tint: Color = .orange

    var body: some View {
        Label {
            Text(text).fixedSize(horizontal: false, vertical: true)
        } icon: {
            Image(systemName: systemImage).foregroundStyle(tint)
        }
        .font(.callout)
    }
}

func formatMs(_ ms: Double, decimals: Int = 1) -> String {
    String(format: "%.\(decimals)f ms", ms)
}

func formatDbfs(_ db: Float) -> String {
    String(format: "%.0f dBFS", db)
}
