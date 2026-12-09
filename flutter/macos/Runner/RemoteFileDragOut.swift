import Cocoa
import FlutterMacOS

@available(macOS 10.15.4, *)
final class RemoteFileDragOutChannel {
    private let channel: FlutterMethodChannel
    private var active: RemoteFilePromiseBatch?
    private var monitor: Any?

    static func register(with registrar: FlutterPluginRegistrar) {
        let bridge = RemoteFileDragOutChannel(messenger: registrar.messenger)
        bridge.channel.setMethodCallHandler { call, result in
            guard call.method == "begin" else {
                result(FlutterMethodNotImplemented)
                return
            }
            guard let view = registrar.view else { result(false); return }
            bridge.begin(view: view, arguments: call.arguments, result: result)
        }
    }

    private init(messenger: FlutterBinaryMessenger) {
        channel = FlutterMethodChannel(
            name: "org.rustdesk.rustdesk/file_drag_out", binaryMessenger: messenger
        )
    }

    private func begin(view: NSView, arguments: Any?, result: @escaping FlutterResult) {
        guard active == nil, monitor == nil, let window = view.window,
              NSEvent.pressedMouseButtons == 1,
              !window.frame.contains(NSEvent.mouseLocation),
              let args = arguments as? [String: Any],
              let id = args["id"] as? NSNumber,
              let entries = args["files"] as? [[String: Any]],
              !entries.isEmpty, entries.count <= 32 else {
            result(false)
            return
        }
        var files: [(name: String, size: Int64)] = []
        for entry in entries {
            guard let name = entry["name"] as? String,
                  !name.isEmpty, name != ".", name != "..", !name.contains("/"),
                  let size = (entry["size"] as? NSNumber)?.int64Value, size >= 0 else {
                result(false)
                return
            }
            files.append((name, size))
        }

        func start(_ event: NSEvent) {
            let batch = RemoteFilePromiseBatch(files: files) { index, offset, reply in
                DispatchQueue.main.async {
                    self.channel.invokeMethod("read", arguments: ["id": id, "index": index, "offset": offset]) { value in
                        if let bytes = value as? FlutterStandardTypedData {
                            reply(.success(bytes.data))
                        } else {
                            reply(.failure(RemoteFilePromise.TransferError.readFailed))
                        }
                    }
                }
            } onFinish: { [weak self] in
                self?.active = nil
                self?.channel.invokeMethod("finished", arguments: ["id": id])
            }
            active = batch
            batch.start(in: view, with: event)
            result(true)
        }

        // Use a real mouse-dragged event from this window. A promise received
        // after the button was released cannot start another drag.
        if let event = NSApp.currentEvent, event.type == .leftMouseDragged,
           event.window === window, ProcessInfo.processInfo.systemUptime - event.timestamp < 1 {
            start(event)
            return
        }

        var waiting = true
        func stopWaiting() {
            waiting = false
            if let monitor = self.monitor { NSEvent.removeMonitor(monitor) }
            self.monitor = nil
        }
        monitor = NSEvent.addLocalMonitorForEvents(matching: [.leftMouseDragged, .leftMouseUp]) { event in
            if event.type == .leftMouseUp || event.window !== window ||
                window.frame.contains(NSEvent.mouseLocation) {
                stopWaiting()
                result(false)
                return event
            }
            stopWaiting()
            start(event)
            return nil
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.6) {
            if waiting {
                stopWaiting()
                result(false)
            }
        }
    }
}

@available(macOS 10.15.4, *)
final class RemoteFilePromiseBatch: NSObject, NSDraggingSource {
    private var promises: [RemoteFilePromise] = []
    private var remaining: Set<Int>
    private var ended = false
    private var onFinish: (() -> Void)?

    init(files: [(name: String, size: Int64)],
         read: @escaping (Int, Int64, @escaping (Result<Data, Error>) -> Void) -> Void,
         onFinish: @escaping () -> Void) {
        remaining = Set(files.indices)
        self.onFinish = onFinish
        super.init()
        promises = files.enumerated().map { index, file in
            RemoteFilePromise(name: file.name, size: file.size, read: { offset, reply in
                read(index, offset, reply)
            }, onFinish: { [weak self] in
                self?.remaining.remove(index)
                self?.finishIfDone()
            })
        }
    }

    func start(in view: NSView, with event: NSEvent) {
        let point = view.convert(event.locationInWindow, from: nil)
        let icon = NSImage(named: NSImage.multipleDocumentsName)
        let items = promises.map { $0.draggingItem(at: point, icon: icon) }
        let session = view.beginDraggingSession(with: items, event: event, source: self)
        session.draggingFormation = .pile
    }

    func draggingSession(_ session: NSDraggingSession,
                         sourceOperationMaskFor context: NSDraggingContext) -> NSDragOperation {
        return .copy
    }

    func draggingSession(_ session: NSDraggingSession, endedAt screenPoint: NSPoint,
                         operation: NSDragOperation) {
        ended = true
        if !operation.contains(.copy) {
            cancelUnwrittenPromises()
        } else {
            DispatchQueue.main.asyncAfter(deadline: .now() + 25) { [weak self] in
                self?.cancelUnwrittenPromises()
            }
        }
        finishIfDone()
    }

    private func cancelUnwrittenPromises() {
        promises.forEach { $0.cancelIfUnwritten() }
    }

    private func finishIfDone() {
        guard ended, remaining.isEmpty else { return }
        let callback = onFinish
        onFinish = nil
        callback?()
    }
}

@available(macOS 10.15.4, *)
final class RemoteFilePromise: NSObject, NSFilePromiseProviderDelegate {
    enum TransferError: LocalizedError {
        case readFailed, invalidBlock, couldNotCreateFile

        var errorDescription: String? {
            switch self {
            case .readFailed: return "Could not read the dragged file from the remote computer."
            case .invalidBlock: return "The remote computer returned an invalid file block."
            case .couldNotCreateFile: return "Could not create the promised file."
            }
        }
    }

    private let name: String
    private let size: Int64
    private let read: (Int64, @escaping (Result<Data, Error>) -> Void) -> Void
    private var onFinish: (() -> Void)?
    private let work = OperationQueue()
    private var writing = false  // Accessed on the main queue.

    init(name: String, size: Int64,
         read: @escaping (Int64, @escaping (Result<Data, Error>) -> Void) -> Void,
         onFinish: @escaping () -> Void) {
        self.name = name
        self.size = size
        self.read = read
        self.onFinish = onFinish
        work.maxConcurrentOperationCount = 1
        work.qualityOfService = .userInitiated
    }

    func draggingItem(at point: NSPoint, icon: NSImage?) -> NSDraggingItem {
        let provider = NSFilePromiseProvider(fileType: "public.data", delegate: self)
        let item = NSDraggingItem(pasteboardWriter: provider)
        item.setDraggingFrame(NSRect(x: point.x - 16, y: point.y - 16, width: 32, height: 32), contents: icon)
        return item
    }

    func cancelIfUnwritten() {
        if !writing { finish() }
    }

    private func finish() {
        let callback = onFinish
        onFinish = nil
        callback?()
    }

    func filePromiseProvider(_ provider: NSFilePromiseProvider, fileNameForType fileType: String) -> String {
        return name
    }

    func operationQueue(for provider: NSFilePromiseProvider) -> OperationQueue { work }

    func filePromiseProvider(_ provider: NSFilePromiseProvider, writePromiseTo url: URL,
                             completionHandler: @escaping (Error?) -> Void) {
        DispatchQueue.main.async {
            guard self.onFinish != nil, !self.writing else {
                completionHandler(TransferError.readFailed)
                return
            }
            self.writing = true
            self.work.addOperation {
                self.write(to: url, completion: completionHandler)
            }
        }
    }

    private func write(to destination: URL, completion: @escaping (Error?) -> Void) {
        let manager = FileManager.default
        let staging = destination.deletingLastPathComponent()
            .appendingPathComponent(".subnetdesk-drag-\(UUID().uuidString)", isDirectory: true)
        var ownsStaging = false
        func complete(_ error: Error?) {
            if ownsStaging {
                do { try manager.removeItem(at: staging) }
                catch { NSLog("[SubnetDesk] Could not clean up promised file: %@", error.localizedDescription) }
            }
            completion(error)
            DispatchQueue.main.async { self.finish() }
        }
        do {
            try manager.createDirectory(at: staging, withIntermediateDirectories: false,
                                        attributes: [.posixPermissions: 0o700])
            ownsStaging = true
            let temporaryFile = staging.appendingPathComponent("file")
            guard manager.createFile(atPath: temporaryFile.path, contents: nil) else {
                throw TransferError.couldNotCreateFile
            }
            let file = try FileHandle(forWritingTo: temporaryFile)
            writeBlocks(to: file, offset: 0) { error in
                do {
                    try file.close()
                    if let error = error { throw error }
                    // Finder may reserve the promised destination until our completion runs.
                    // Publish onto its supplied URL atomically, replacing that reservation.
                    let moved = temporaryFile.withUnsafeFileSystemRepresentation { from in
                        destination.withUnsafeFileSystemRepresentation { to in
                            guard let from = from, let to = to else { return EINVAL }
                            return rename(from, to) == 0 ? 0 : errno
                        }
                    }
                    if moved != 0 { throw POSIXError(POSIXErrorCode(rawValue: moved) ?? .EIO) }
                    complete(nil)
                } catch { complete(error) }
            }
        } catch { complete(error) }
    }

    private func writeBlocks(to file: FileHandle, offset: Int64, completion: @escaping (Error?) -> Void) {
        if offset == size {
            completion(nil)
            return
        }
        read(offset) { result in
            self.work.addOperation {
                do {
                    let bytes = try result.get()
                    guard !bytes.isEmpty, bytes.count <= 512 * 1024,
                          Int64(bytes.count) <= self.size - offset else {
                        throw TransferError.invalidBlock
                    }
                    try file.write(contentsOf: bytes)
                    self.writeBlocks(to: file, offset: offset + Int64(bytes.count), completion: completion)
                } catch { completion(error) }
            }
        }
    }
}
