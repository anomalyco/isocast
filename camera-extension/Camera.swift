// Isocast's CMIO camera extension. The client queue serializes all state;
// sink completions re-enter it. Samples already carry IOSurfaces: forwarding
// retains them through CMIO, never copies pixels or overwrites a held buffer.
import Foundation
import CoreMediaIO
import CoreVideo
import CoreGraphics
import CoreText
import IOKit.audio
import Security
import Darwin
import os

let log = Logger(subsystem: "dev.isocast.isocastd.camera", category: "producer")

// CMIO supplies signingID and pid (this SDK exposes no client audit token).
// On macOS 26/27 CMIO reports signingID "unknown" for the engine's producer,
// and cmioextension.sb denies reading /Applications, which makes Security's
// SecCodeCopyGuestWithAttributes and SecStaticCodeCreateWithPath fail with
// errSecErrnoBase + EPERM (100001). When live Security lookup is denied, fall
// back to querying the kernel's AMFI/CoreTrust code-signing state via csops(2)
// (allowed cross-UID under stock cmioextension.sb, zero disk reads, zero extra
// entitlements), requiring a dynamically valid, non-ad-hoc, non-debugged Apple
// Developer ID or Apple Development signature for team 9G68SMNHEU and
// identifier dev.isocast.isocastd, pinned to the same process instance
// (uniqueid + idversion) across all syscalls. Decisions are logged:
// `log stream --predicate 'subsystem == "dev.isocast.isocastd.camera"'`.
let producerIdentifier = "dev.isocast.isocastd"
let producerTeamID = "9G68SMNHEU"
let producerRule = #"anchor apple generic and identifier "dev.isocast.isocastd" and certificate leaf[subject.OU] = "9G68SMNHEU""#

@_silgen_name("csops")
private func darwin_csops(_ pid: pid_t, _ ops: UInt32, _ useraddr: UnsafeMutableRawPointer?, _ usersize: size_t) -> Int32

private let csOpsStatus: UInt32 = 0              // CS_OPS_STATUS
private let csOpsIdentity: UInt32 = 11           // CS_OPS_IDENTITY
private let csOpsTeamID: UInt32 = 14             // CS_OPS_TEAMID
private let csOpsValidationCategory: UInt32 = 17 // CS_OPS_VALIDATION_CATEGORY

private let csValid: UInt32 = 0x0000_0001        // CS_VALID
private let csAdhoc: UInt32 = 0x0000_0002        // CS_ADHOC
private let csLinkerSigned: UInt32 = 0x0002_0000 // CS_LINKER_SIGNED
private let csDebugged: UInt32 = 0x1000_0000     // CS_DEBUGGED
private let csSigned: UInt32 = 0x2000_0000       // CS_SIGNED

private let csValidationCategoryDevelopment: UInt32 = 3 // CS_VALIDATION_CATEGORY_DEVELOPMENT
private let csValidationCategoryDeveloperID: UInt32 = 6 // CS_VALIDATION_CATEGORY_DEVELOPER_ID

private let procPidUniqIdentifierInfo: Int32 = 17       // PROC_PIDUNIQIDENTIFIERINFO

private struct ProcUniqIdentifierInfo {
    var uuid: (UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8,
               UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8, UInt8) =
        (0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)
    var uniqueid: UInt64 = 0
    var puniqueid: UInt64 = 0
    var idversion: Int32 = 0
    var origPpidversion: Int32 = 0
    var reserve2: UInt64 = 0
    var reserve3: UInt64 = 0
}

private struct ProcessInstance: Equatable {
    let uniqueid: UInt64
    let idversion: Int32
}

private func processInstance(pid: pid_t) -> (value: ProcessInstance?, err: Int32) {
    var info = ProcUniqIdentifierInfo()
    let expected = Int32(MemoryLayout<ProcUniqIdentifierInfo>.size)
    precondition(expected == 56)
    errno = 0
    let copied = withUnsafeMutableBytes(of: &info) { raw in
        proc_pidinfo(pid, procPidUniqIdentifierInfo, 0, raw.baseAddress, expected)
    }
    guard copied == expected else { return (nil, errno) }
    return (ProcessInstance(uniqueid: info.uniqueid, idversion: info.idversion), 0)
}

private func csopsUInt32(_ pid: pid_t, op: UInt32) -> (value: UInt32?, err: Int32) {
    var value: UInt32 = 0
    errno = 0
    let rc = withUnsafeMutableBytes(of: &value) { raw in
        darwin_csops(pid, op, raw.baseAddress, raw.count)
    }
    guard rc == 0 else { return (nil, errno) }
    return (value, 0)
}

private func csopsString(_ pid: pid_t, op: UInt32, capacity: Int = 256) -> (value: String?, err: Int32) {
    precondition(capacity >= 8)
    var buffer = [UInt8](repeating: 0, count: capacity)
    errno = 0
    let rc = buffer.withUnsafeMutableBytes { raw in
        darwin_csops(pid, op, raw.baseAddress, raw.count)
    }
    guard rc == 0 else { return (nil, errno) }
    let totalLength = Int(
        (UInt32(buffer[4]) << 24) |
        (UInt32(buffer[5]) << 16) |
        (UInt32(buffer[6]) << 8) |
        UInt32(buffer[7])
    )
    guard totalLength > 8, totalLength <= buffer.count, buffer[totalLength - 1] == 0 else {
        return (nil, EINVAL)
    }
    let payload = buffer[8 ..< (totalLength - 1)]
    guard !payload.contains(0), let value = String(bytes: payload, encoding: .utf8) else {
        return (nil, EINVAL)
    }
    return (value, 0)
}

func kernelProducerStatusAllowed(_ status: UInt32) -> Bool {
    let required = csValid | csSigned
    let forbidden = csAdhoc | csLinkerSigned | csDebugged
    return (status & required) == required && (status & forbidden) == 0
}

func kernelProducerCodeAllowed(
    pid: pid_t,
    expectedIdentifier: String = producerIdentifier,
    expectedTeamID: String = producerTeamID,
    liveError: OSStatus
) -> Bool {
    guard pid > 0 else {
        log.error("refused producer with invalid pid \(pid, privacy: .public)")
        return false
    }
    let before = processInstance(pid: pid)
    guard let beforeInstance = before.value else {
        log.error("refused producer pid \(pid, privacy: .public): process identity lookup failed (errno \(before.err, privacy: .public); live: \(liveError, privacy: .public))")
        return false
    }
    let statusResult = csopsUInt32(pid, op: csOpsStatus)
    guard let status = statusResult.value else {
        log.error("refused producer pid \(pid, privacy: .public): kernel code-signing status lookup failed (errno \(statusResult.err, privacy: .public); live: \(liveError, privacy: .public))")
        return false
    }
    guard kernelProducerStatusAllowed(status) else {
        log.error("refused producer pid \(pid, privacy: .public): disallowed code-signing status 0x\(String(status, radix: 16), privacy: .public)")
        return false
    }
    let categoryResult = csopsUInt32(pid, op: csOpsValidationCategory)
    guard let category = categoryResult.value else {
        log.error("refused producer pid \(pid, privacy: .public): kernel validation category lookup failed (errno \(categoryResult.err, privacy: .public); live: \(liveError, privacy: .public))")
        return false
    }
    guard category == csValidationCategoryDeveloperID || category == csValidationCategoryDevelopment else {
        log.error("refused producer pid \(pid, privacy: .public): untrusted validation category \(category, privacy: .public) (live: \(liveError, privacy: .public))")
        return false
    }
    let teamResult = csopsString(pid, op: csOpsTeamID, capacity: 128)
    guard let teamID = teamResult.value else {
        log.error("refused producer pid \(pid, privacy: .public): kernel team id lookup failed (errno \(teamResult.err, privacy: .public); live: \(liveError, privacy: .public))")
        return false
    }
    guard teamID == expectedTeamID else {
        log.error("refused producer pid \(pid, privacy: .public): unexpected team id \(teamID, privacy: .public)")
        return false
    }
    let identityResult = csopsString(pid, op: csOpsIdentity, capacity: 256)
    guard let identity = identityResult.value else {
        log.error("refused producer pid \(pid, privacy: .public): kernel signing id lookup failed (errno \(identityResult.err, privacy: .public); live: \(liveError, privacy: .public))")
        return false
    }
    guard identity == expectedIdentifier else {
        log.error("refused producer pid \(pid, privacy: .public): unexpected kernel signing id \(identity, privacy: .public)")
        return false
    }
    let recheckStatus = csopsUInt32(pid, op: csOpsStatus)
    guard let finalStatus = recheckStatus.value, kernelProducerStatusAllowed(finalStatus) else {
        log.error("refused producer pid \(pid, privacy: .public): code-signing status changed during check (errno \(recheckStatus.err, privacy: .public))")
        return false
    }
    let after = processInstance(pid: pid)
    guard let afterInstance = after.value, afterInstance == beforeInstance else {
        log.error("refused producer pid \(pid, privacy: .public): process changed during code-signing check (errno \(after.err, privacy: .public))")
        return false
    }
    log.notice("producer pid \(pid, privacy: .public) verified via kernel csops (category \(category, privacy: .public), status 0x\(String(finalStatus, radix: 16), privacy: .public); live: \(liveError, privacy: .public))")
    return true
}

func producerCodeAllowed(signingID: String?, pid: pid_t) -> Bool {
    guard pid > 0 else {
        log.error("refused producer with invalid pid \(pid, privacy: .public)")
        return false
    }
    guard signingID == nil || signingID == "unknown" || signingID == producerIdentifier else {
        log.error("refused producer pid \(pid, privacy: .public): signing id \(signingID ?? "none", privacy: .public)")
        return false
    }
    var requirement: SecRequirement?
    guard SecRequirementCreateWithString(producerRule as CFString, SecCSFlags(rawValue: 0), &requirement) == errSecSuccess,
          let requirement else { return false }
    var code: SecCode?
    let attributes = [kSecGuestAttributePid: NSNumber(value: pid)] as CFDictionary
    let copied = SecCodeCopyGuestWithAttributes(nil, attributes, SecCSFlags(rawValue: 0), &code)
    if copied == errSecSuccess, let code {
        let valid = SecCodeCheckValidity(code, SecCSFlags(rawValue: 0), requirement)
        log.notice("producer pid \(pid, privacy: .public) live signature check \(valid, privacy: .public)")
        return valid == errSecSuccess
    }
    return kernelProducerCodeAllowed(pid: pid, liveError: copied)
}

let cameraQueue = DispatchQueue(label: "dev.isocast.camera", qos: .userInteractive,
                                autoreleaseFrequency: .workItem)
let sizes: [(Int, Int)] = [(1920,1080), (1280,720), (2560,1440), (3840,2160), (1080,1920), (720,1280)]
// Custom read-only CMIO device property ("isvw", global scope, element 0):
// "1" while at least one output viewer is connected, "0" otherwise.
let viewersProperty = CMIOExtensionProperty(rawValue: "4cc_isvw_glob_0000")
let candidateTTL: UInt64 = 5_000_000_000

func hostNanos(_ time: CMTime) -> UInt64? {
    let scaled = CMTimeConvertScale(time, timescale: 1_000_000_000, method: .roundHalfAwayFromZero)
    guard scaled.isValid, scaled.seconds.isFinite, scaled.value >= 0 else { return nil }
    return UInt64(scaled.value)
}

func problem(_ message: String) -> NSError {
    NSError(domain: "dev.isocast.isocastd.camera", code: 1,
            userInfo: [NSLocalizedDescriptionKey: message])
}

// Negotiation is independent of CMIO notification delivery. Consumers keep
// preferences for standby; a connected producer supplies the effective format.
struct CameraFormatState {
    var inputIndex = 0
    var inputDuration = CMTime(value: 1, timescale: 60)
    private var requestedIndex = 0
    private var requestedDuration = CMTime(value: 1, timescale: 60)
    mutating func configure(index: Int?, duration: CMTime?, sink: Bool, producing: Bool) throws {
        let index = index ?? (sink ? inputIndex : requestedIndex)
        let duration = duration ?? (sink ? inputDuration : requestedDuration)
        guard sizes.indices.contains(index) else {
            throw problem("virtual_camera.width/height: choose an advertised format index 0–5")
        }
        guard duration.isValid, duration.seconds.isFinite,
              CMTimeCompare(duration, CMTime(value: 1, timescale: 240)) >= 0,
              CMTimeCompare(duration, CMTime(value: 1, timescale: 1)) <= 0 else {
            throw problem("virtual_camera.fps: choose a frame duration between 1/240 and 1 second")
        }
        if sink {
            guard !producing || (index == inputIndex && CMTimeCompare(duration, inputDuration) == 0) else {
                throw problem("virtual_camera: stop the current Isocast producer before changing its sink format")
            }
            inputIndex = index; inputDuration = duration
        } else {
            requestedIndex = index; requestedDuration = duration
        }
    }
    func effective(producing: Bool) -> (Int, CMTime) {
        producing ? (inputIndex, inputDuration) : (requestedIndex, requestedDuration)
    }
}

struct CameraPresentationClock {
    var last = CMTime.invalid
    // Keep live PTS anchored to the host clock instead of adding a persistent
    // offset that can pin or ratchet presentation timestamps into the future.
    func next(_ pts: CMTime) -> CMTime? {
        guard pts.isValid, pts.seconds.isFinite else { return nil }
        if last.isValid && CMTimeCompare(pts, last) <= 0 { return nil }
        return pts
    }
}

func tag(_ pixels: CVPixelBuffer) {
    CVBufferSetAttachment(pixels, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2, .shouldPropagate)
    CVBufferSetAttachment(pixels, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_ITU_R_709_2, .shouldPropagate)
    CVBufferSetAttachment(pixels, kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2, .shouldPropagate)
}

func format(_ width: Int, _ height: Int) -> CMVideoFormatDescription {
    let tags: [CFString: Any] = [
        kCMFormatDescriptionExtension_ColorPrimaries: kCVImageBufferColorPrimaries_ITU_R_709_2,
        kCMFormatDescriptionExtension_TransferFunction: kCVImageBufferTransferFunction_ITU_R_709_2,
        kCMFormatDescriptionExtension_YCbCrMatrix: kCVImageBufferYCbCrMatrix_ITU_R_709_2,
    ]
    var description: CMVideoFormatDescription?
    precondition(CMVideoFormatDescriptionCreate(allocator: nil, codecType: kCVPixelFormatType_32BGRA,
        width: Int32(width), height: Int32(height), extensions: tags as CFDictionary,
        formatDescriptionOut: &description) == noErr)
    return description!
}

final class CameraDevice: NSObject, CMIOExtensionDeviceSource {
    private(set) var device: CMIOExtensionDevice!
    private(set) var output: CameraStream!
    private(set) var input: CameraStream!
    var index = 0
    var duration = CMTime(value: 1, timescale: 60)
    private var negotiation = CameraFormatState()
    var inputIndex: Int { negotiation.inputIndex }
    var inputDuration: CMTime { negotiation.inputDuration }
    var viewers = 0
    var producer: CMIOExtensionClient?
    private var generation: UInt64 = 0
    private var lastArrival: UInt64 = 0
    private var clock = CameraPresentationClock()
    private var lastPTS: CMTime { get { clock.last } set { clock.last = newValue } }
    private var timer: DispatchSourceTimer?
    private var card: CVPixelBuffer?

    override init() {
        super.init()
        device = CMIOExtensionDevice(localizedName: "Isocast Virtual Camera",
            deviceID: UUID(uuidString: "D07A1962-6A48-4BD3-9074-DA9D25FC0141")!, legacyDeviceID: nil, source: self)
        output = CameraStream(self, .source, "E84BC672-697D-481D-812E-425D93011C56")
        input = CameraStream(self, .sink, "A7CC5314-A844-4BC0-8824-5EAC767E2B11")
        do { try device.addStream(output.stream); try device.addStream(input.stream) }
        catch { fatalError("Isocast streams: \(error)") }
    }

    private func viewersState() -> CMIOExtensionPropertyState<AnyObject> {
        let value: NSString = viewers > 0 ? "1" : "0"
        let attrs = CMIOExtensionPropertyAttributes<AnyObject>(
            minValue: nil, maxValue: nil, validValues: nil, readOnly: true)
        return CMIOExtensionPropertyState<AnyObject>(value: value, attributes: attrs)
    }

    var availableProperties: Set<CMIOExtensionProperty> { [.deviceTransportType, .deviceModel, viewersProperty] }
    func deviceProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionDeviceProperties {
        let result = CMIOExtensionDeviceProperties(dictionary: [:])
        if properties.contains(.deviceTransportType) { result.transportType = kIOAudioDeviceTransportTypeVirtual }
        if properties.contains(.deviceModel) { result.model = "Isocast Virtual Camera" }
        if properties.contains(viewersProperty) { result.setPropertyState(viewersState(), forProperty: viewersProperty) }
        return result
    }
    func setDeviceProperties(_ properties: CMIOExtensionDeviceProperties) throws {}

    func configure(index newIndex: Int?, duration newDuration: CMTime?, sink: Bool) throws {
        try negotiation.configure(index: newIndex, duration: newDuration, sink: sink, producing: producer != nil)
        if sink {
            input.stream.notifyPropertiesChanged(states(inputIndex, inputDuration))
        }
        updateOutput()
    }

    private func states(_ index: Int, _ duration: CMTime) -> [CMIOExtensionProperty: CMIOExtensionPropertyState<AnyObject>] {
        [.streamActiveFormatIndex: CMIOExtensionPropertyState(value: NSNumber(value: index)),
         .streamFrameDuration: CMIOExtensionPropertyState(value: CMTimeCopyAsDictionary(duration, allocator: nil)! as NSDictionary)]
    }

    private func updateOutput() {
        let (wantedIndex, wantedDuration) = negotiation.effective(producing: producer != nil)
        let changed = index != wantedIndex || CMTimeCompare(duration, wantedDuration) != 0
        index = wantedIndex; duration = wantedDuration
        if changed {
            card = nil
            if let timer { timer.schedule(deadline: .now(), repeating: duration.seconds, leeway: .milliseconds(1)) }
        }
        output.stream.notifyPropertiesChanged(states(index, duration))
    }

    func startOutput() {
        let wasEmpty = viewers == 0
        viewers += 1
        if wasEmpty { device.notifyPropertiesChanged([viewersProperty: viewersState()]) }
        guard timer == nil else { return }
        let timer = DispatchSource.makeTimerSource(flags: .strict, queue: cameraQueue)
        timer.schedule(deadline: .now(), repeating: duration.seconds, leeway: .milliseconds(1))
        timer.setEventHandler { [weak self] in
            guard let self else { return }
            let now = DispatchTime.now().uptimeNanoseconds
            let stale = UInt64(max(0.5, self.duration.seconds * 3) * 1e9)
            if self.lastArrival == 0 || now &- self.lastArrival > stale { self.sendCard() }
        }
        self.timer = timer; timer.resume()
    }

    func stopOutput() {
        let wasActive = viewers > 0
        viewers = max(0, viewers - 1)
        if viewers == 0 {
            timer?.cancel(); timer = nil; lastPTS = .invalid; lastArrival = 0; card = nil
            if wasActive { device.notifyPropertiesChanged([viewersProperty: viewersState()]) }
        }
    }

    func startInput(_ client: CMIOExtensionClient) throws {
        guard producer == nil else { throw problem("Isocast camera already has a producer") }
        producer = client; generation &+= 1
        updateOutput()
        consume(client, generation)
    }

    func stopInput() {
        producer = nil; generation &+= 1; lastArrival = 0; updateOutput()
        if viewers > 0 { sendCard() }
    }

    private func consume(_ client: CMIOExtensionClient, _ epoch: UInt64) {
        guard producer != nil && generation == epoch else { return }
        input.stream.consumeSampleBuffer(from: client) { [weak self] sample, sequence, discontinuity, more, error in
            cameraQueue.async {
                guard let self, self.producer != nil, self.generation == epoch else { return }
                if let sample, error == nil {
                    self.forward(sample, discontinuity)
                    self.input.stream.notifyScheduledOutputChanged(CMIOExtensionScheduledOutput(
                        sequenceNumber: sequence, hostTimeInNanoseconds: DispatchTime.now().uptimeNanoseconds))
                }
                // Already off CMIO's callback stack on cameraQueue: drain
                // immediately only when CMIO reports more with no error;
                // otherwise wait a bounded fraction of a frame to cut jitter
                // without busy-spinning on empty queues or errors.
                if error == nil && more {
                    self.consume(client, epoch)
                    return
                }
                let poll = min(0.05, max(0.002, self.inputDuration.seconds / 4.0))
                let delay = DispatchTimeInterval.nanoseconds(Int(poll * 1e9))
                cameraQueue.asyncAfter(deadline: .now() + delay) { [weak self] in self?.consume(client, epoch) }
            }
        }
    }

    private func forward(_ sample: CMSampleBuffer, _ discontinuity: CMIOExtensionStream.DiscontinuityFlags) {
        guard let pixels = CMSampleBufferGetImageBuffer(sample), CVPixelBufferGetIOSurface(pixels) != nil,
              CVPixelBufferGetPixelFormatType(pixels) == kCVPixelFormatType_32BGRA,
              CVPixelBufferGetWidth(pixels) == sizes[index].0, CVPixelBufferGetHeight(pixels) == sizes[index].1 else { return }
        let pts = CMSampleBufferGetPresentationTimeStamp(sample)
        let now = CMClockGetTime(CMClockGetHostTimeClock())
        guard pts.isValid, pts.seconds.isFinite,
              CMTimeSubtract(now, pts).seconds < max(0.5, duration.seconds * 3),
              CMTimeSubtract(pts, now).seconds < 0.1 else { return }
        lastArrival = DispatchTime.now().uptimeNanoseconds
        guard viewers > 0 else { return }
        guard let presented = clock.next(pts), let hostTime = hostNanos(presented) else { return }
        var timing = CMSampleTimingInfo(duration: inputDuration, presentationTimeStamp: presented, decodeTimeStamp: .invalid)
        var timed: CMSampleBuffer?
        guard CMSampleBufferCreateCopyWithNewTiming(allocator: nil, sampleBuffer: sample,
            sampleTimingEntryCount: 1, sampleTimingArray: &timing, sampleBufferOut: &timed) == noErr, let timed else { return }
        // Timing-only copy; same IOSurface. Preserve capture PTS for diagnosis.
        CMSetAttachment(timed, key: "dev.isocast.program-pts-ns" as CFString,
                        value: NSNumber(value: pts.seconds * 1e9), attachmentMode: kCMAttachmentMode_ShouldPropagate)
        output.stream.send(timed, discontinuity: discontinuity,
                           hostTimeInNanoseconds: hostTime)
        lastPTS = presented
    }


    private func sendCard() {
        guard let pts = clock.next(CMClockGetTime(CMClockGetHostTimeClock())),
              let hostTime = hostNanos(pts) else { return }
        if card == nil { card = waitingCard(sizes[index].0, sizes[index].1) }
        guard let card else { return }
        var description: CMVideoFormatDescription?
        guard CMVideoFormatDescriptionCreateForImageBuffer(allocator: nil, imageBuffer: card,
            formatDescriptionOut: &description) == noErr, let description else { return }
        var timing = CMSampleTimingInfo(duration: duration,
            presentationTimeStamp: pts, decodeTimeStamp: .invalid)
        var sample: CMSampleBuffer?
        guard CMSampleBufferCreateForImageBuffer(allocator: nil, imageBuffer: card, dataReady: true,
            makeDataReadyCallback: nil, refcon: nil, formatDescription: description,
            sampleTiming: &timing, sampleBufferOut: &sample) == noErr, let sample else { return }
        lastPTS = pts
        output.stream.send(sample, discontinuity: [], hostTimeInNanoseconds: hostTime)
    }
}

// One immutable card per format; its pixels are never redrawn while a
// consumer holds them. BGRA, full-range RGB with Rec.709 primaries/transfer.
func waitingCard(_ width: Int, _ height: Int) -> CVPixelBuffer? {
    var pixels: CVPixelBuffer?
    let attributes: [CFString: Any] = [kCVPixelBufferIOSurfacePropertiesKey: [:]]
    guard CVPixelBufferCreate(nil, width, height, kCVPixelFormatType_32BGRA,
        attributes as CFDictionary, &pixels) == kCVReturnSuccess, let pixels else { return nil }
    guard CVPixelBufferLockBaseAddress(pixels, []) == kCVReturnSuccess else { return nil }
    defer { CVPixelBufferUnlockBaseAddress(pixels, []) }
    guard let context = CGContext(data: CVPixelBufferGetBaseAddress(pixels), width: width, height: height,
        bitsPerComponent: 8, bytesPerRow: CVPixelBufferGetBytesPerRow(pixels),
        space: CGColorSpace(name: CGColorSpace.itur_709)!,
        bitmapInfo: CGBitmapInfo.byteOrder32Little.rawValue | CGImageAlphaInfo.premultipliedFirst.rawValue) else { return nil }
    context.setFillColor(CGColor(gray: 0.06, alpha: 1))
    context.fill(CGRect(x: 0, y: 0, width: width, height: height))
    let scale = CGFloat(min(width, height)) / 1080
    for (text, pointSize, offset, gray) in [("Isocast", 72.0, 12.0, 0.92), ("Virtual Camera · Waiting for video", 24.0, -50.0, 0.55)] {
        let font = CTFontCreateWithName("HelveticaNeue" as CFString, pointSize * scale, nil)
        let attributes: [NSAttributedString.Key: Any] = [.init(kCTFontAttributeName as String): font,
            .init(kCTForegroundColorAttributeName as String): CGColor(gray: gray, alpha: 1)]
        let line = CTLineCreateWithAttributedString(NSAttributedString(string: text, attributes: attributes))
        let bounds = CTLineGetBoundsWithOptions(line, .useGlyphPathBounds)
        context.textPosition = CGPoint(x: (CGFloat(width)-bounds.width)/2, y: CGFloat(height)/2 + offset*scale)
        CTLineDraw(line, context)
    }
    tag(pixels)
    return pixels
}

final class CameraStream: NSObject, CMIOExtensionStreamSource {
    private(set) var stream: CMIOExtensionStream!
    unowned let owner: CameraDevice
    let direction: CMIOExtensionStream.Direction
    private var candidates: [UUID: (client: CMIOExtensionClient, expires: UInt64)] = [:]
    private func pruneCandidates(now: UInt64 = DispatchTime.now().uptimeNanoseconds) {
        candidates = candidates.filter { $0.value.expires > now }
    }
    let formats: [CMIOExtensionStreamFormat] = sizes.map { w,h in
        CMIOExtensionStreamFormat(formatDescription: format(w,h), maxFrameDuration: CMTime(value: 1,timescale: 1),
                                  minFrameDuration: CMTime(value: 1,timescale: 240), validFrameDurations: nil)
    }
    init(_ owner: CameraDevice, _ direction: CMIOExtensionStream.Direction, _ id: String) {
        self.owner = owner; self.direction = direction
        super.init()
        stream = CMIOExtensionStream(localizedName: direction == .source ? "Isocast Virtual Camera" : "Isocast Camera Sink",
            streamID: UUID(uuidString: id)!, direction: direction, clockType: .hostTime, source: self)
    }
    var availableProperties: Set<CMIOExtensionProperty> {
        direction == .sink ? [.streamActiveFormatIndex, .streamFrameDuration, .streamSinkBufferQueueSize, .streamSinkBuffersRequiredForStartup] : [.streamActiveFormatIndex, .streamFrameDuration]
    }
    func streamProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionStreamProperties {
        let result = CMIOExtensionStreamProperties(dictionary: [:])
        if properties.contains(.streamActiveFormatIndex) { result.activeFormatIndex = direction == .sink ? owner.inputIndex : owner.index }
        if properties.contains(.streamFrameDuration) { result.frameDuration = direction == .sink ? owner.inputDuration : owner.duration }
        if properties.contains(.streamSinkBufferQueueSize) { result.sinkBufferQueueSize = 4 }
        if properties.contains(.streamSinkBuffersRequiredForStartup) { result.sinkBuffersRequiredForStartup = 1 }
        return result
    }
    func setStreamProperties(_ properties: CMIOExtensionStreamProperties) throws {
        try owner.configure(index: properties.activeFormatIndex, duration: properties.frameDuration, sink: direction == .sink)
    }
    func authorizedToStartStream(for client: CMIOExtensionClient) -> Bool {
        if direction == .sink {
            let now = DispatchTime.now().uptimeNanoseconds
            pruneCandidates(now: now)
            guard producerCodeAllowed(signingID: client.signingID, pid: client.pid) else { return false }
            guard owner.producer == nil, candidates.isEmpty || candidates[client.clientID] != nil else {
                log.error("refused producer pid \(client.pid, privacy: .public): another producer holds the sink")
                return false
            }
            candidates[client.clientID] = (client: client, expires: now &+ candidateTTL)
            cameraQueue.asyncAfter(deadline: .now() + .seconds(5)) { [weak self] in
                self?.pruneCandidates()
            }
        }
        return true
    }
    func startStream() throws {
        if direction == .source {
            owner.startOutput()
        } else {
            pruneCandidates()
            guard candidates.count == 1, let entry = candidates.values.first else {
                candidates.removeAll()
                throw problem("No authorized camera producer")
            }
            candidates.removeAll()
            try owner.startInput(entry.client)
        }
    }
    func stopStream() throws {
        if direction == .source { owner.stopOutput() } else { owner.stopInput(); candidates.removeAll() }
    }
    func disconnected(_ client: CMIOExtensionClient) {
        candidates.removeValue(forKey: client.clientID)
        if owner.producer?.clientID == client.clientID { owner.stopInput() }
    }
}

final class CameraProvider: NSObject, CMIOExtensionProviderSource {
    private(set) var provider: CMIOExtensionProvider!
    private let camera = CameraDevice()
    override init() {
        super.init()
        provider = CMIOExtensionProvider(source: self, clientQueue: cameraQueue)
        do { try provider.addDevice(camera.device) } catch { fatalError("Isocast camera: \(error)") }
    }
    func connect(to client: CMIOExtensionClient) throws {}
    func disconnect(from client: CMIOExtensionClient) {
        camera.input.disconnected(client)
    }
    var availableProperties: Set<CMIOExtensionProperty> { [.providerManufacturer] }
    func providerProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionProviderProperties {
        let result = CMIOExtensionProviderProperties(dictionary: [:])
        if properties.contains(.providerManufacturer) { result.manufacturer = "Isocast" }
        return result
    }
    func setProviderProperties(_ properties: CMIOExtensionProviderProperties) throws {}
}
