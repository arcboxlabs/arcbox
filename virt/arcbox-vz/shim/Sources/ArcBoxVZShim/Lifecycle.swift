// VM lifecycle (mirrors src/vm.rs).
//
// Every VZVirtualMachine access — including construction, state precondition
// checks, lifecycle scheduling, and final release — executes on the VM's
// serial queue (VZ asserts queue affinity, ABX-415). Lifecycle calls validate
// preconditions and schedule the VZ operation inside the SAME queue.sync
// closure to eliminate TOCTOU NSException aborts.

import Virtualization

/// Lifecycle completion: fires exactly once, from the VM's dispatch queue,
/// with null on success or a strdup'd error message.
public typealias ABXStateCallback =
    @convention(c) (
        UnsafeMutableRawPointer?, UnsafeMutablePointer<CChar>?
    ) -> Void

/// Dispatch-specific key identifying the serial queue of an `ABXQueueBox`.
private let abxVMQueueKey = DispatchSpecificKey<ObjectIdentifier>()

/// Owns a queue-affine Virtualization.framework object at an explicit +1
/// `Unmanaged` retain count so construction, every borrow, and final release
/// all execute inside `autoreleasepool` on `queue`.
final class ABXQueueBox<Object: AnyObject> {
    private var unmanaged: Unmanaged<Object>?
    let queue: DispatchQueue
    let queueToken: ObjectIdentifier

    init(queue: DispatchQueue, queueToken: ObjectIdentifier? = nil, make: () -> Object) {
        let token: ObjectIdentifier
        if let queueToken {
            token = queueToken
        } else {
            token = ObjectIdentifier(queue)
            queue.setSpecific(key: abxVMQueueKey, value: token)
        }
        self.queue = queue
        self.queueToken = token
        if DispatchQueue.getSpecific(key: abxVMQueueKey) == token {
            self.unmanaged = autoreleasepool {
                Unmanaged.passRetained(make())
            }
        } else {
            self.unmanaged = queue.sync {
                autoreleasepool {
                    Unmanaged.passRetained(make())
                }
            }
        }
    }

    private func borrowObject() -> Object {
        guard let unmanaged else {
            fatalError("ABXQueueBox accessed after release")
        }
        return unmanaged.takeUnretainedValue()
    }

    func sync<R>(_ body: (Object) -> R) -> R {
        if DispatchQueue.getSpecific(key: abxVMQueueKey) == queueToken {
            return autoreleasepool {
                body(borrowObject())
            }
        }
        return queue.sync {
            autoreleasepool {
                body(borrowObject())
            }
        }
    }

    deinit {
        guard let unmanaged else { return }
        self.unmanaged = nil
        if DispatchQueue.getSpecific(key: abxVMQueueKey) == queueToken {
            autoreleasepool {
                unmanaged.release()
            }
        } else {
            queue.sync {
                autoreleasepool {
                    unmanaged.release()
                }
            }
        }
    }
}

/// Pairs a VZVirtualMachine with its serial queue (mirroring what the Rust
/// `VirtualMachine` struct holds).
typealias ABXVMBox = ABXQueueBox<VZVirtualMachine>

/// Pairs a balloon device with the owning VM's serial queue (VZ device
/// objects are queue-affine).
typealias ABXBalloonBox = ABXQueueBox<VZMemoryBalloonDevice>

/// Device-array kinds for `configSetDevices`; values are part of the C ABI
/// (mirrored by the Rust caller).
enum ABXDeviceKind: UInt32 {
    case storage = 0
    case network = 1
    case serial = 2
    case socket = 3
    case entropy = 4
    case directorySharing = 5
    case memoryBalloon = 6
    case graphics = 7
}

/// Applies one device array onto the configuration, borrowing every handle
/// (the configuration retains; the caller keeps its +1s).
func configSetDevices(
    _ config: UnsafeMutableRawPointer,
    _ kind: UInt32,
    _ items: UnsafePointer<UnsafeMutableRawPointer?>?,
    _ count: UInt
) {
    let cfg = abxBorrow(config, as: VZVirtualMachineConfiguration.self)
    var handles: [UnsafeMutableRawPointer] = []
    if let items {
        for index in 0..<Int(count) {
            if let handle = items[index] {
                handles.append(handle)
            }
        }
    }
    guard let deviceKind = ABXDeviceKind(rawValue: kind) else {
        fatalError("configSetDevices: unknown device kind \(kind) — Rust/Swift kind maps drifted")
    }
    switch deviceKind {
    case .storage:
        cfg.storageDevices = handles.map { abxBorrow($0, as: VZStorageDeviceConfiguration.self) }
    case .network:
        cfg.networkDevices = handles.map {
            abxBorrow($0, as: VZNetworkDeviceConfiguration.self)
        }
    case .serial:
        cfg.serialPorts = handles.map { abxBorrow($0, as: VZSerialPortConfiguration.self) }
    case .socket:
        cfg.socketDevices = handles.map { abxBorrow($0, as: VZSocketDeviceConfiguration.self) }
    case .entropy:
        cfg.entropyDevices = handles.map { abxBorrow($0, as: VZEntropyDeviceConfiguration.self) }
    case .directorySharing:
        cfg.directorySharingDevices = handles.map {
            abxBorrow($0, as: VZDirectorySharingDeviceConfiguration.self)
        }
    case .memoryBalloon:
        cfg.memoryBalloonDevices = handles.map {
            abxBorrow($0, as: VZMemoryBalloonDeviceConfiguration.self)
        }
    case .graphics:
        cfg.graphicsDevices = handles.map { abxBorrow($0, as: VZGraphicsDeviceConfiguration.self) }
    }
}

/// Creates the VM on a fresh serial queue and returns its box.
func vmNew(_ config: UnsafeMutableRawPointer) -> UnsafeMutableRawPointer {
    let cfg = abxBorrow(config, as: VZVirtualMachineConfiguration.self)
    let queue = DispatchQueue(label: "com.arcbox.vz.vm")
    return abxRetainedHandle(
        ABXVMBox(queue: queue) {
            VZVirtualMachine(configuration: cfg, queue: queue)
        }
    )
}

/// Raw values match `VZVirtualMachine.State` (stopped=0 … restoring=9); the
/// Rust `VirtualMachineState` enum mirrors them.
func vmState(_ box: UnsafeMutableRawPointer) -> Int64 {
    let vmBox = abxBorrow(box, as: ABXVMBox.self)
    return vmBox.sync { Int64($0.state.rawValue) }
}

func vmCanStop(_ box: UnsafeMutableRawPointer) -> Bool {
    let vmBox = abxBorrow(box, as: ABXVMBox.self)
    return vmBox.sync { $0.canStop }
}

func vmCanPause(_ box: UnsafeMutableRawPointer) -> Bool {
    let vmBox = abxBorrow(box, as: ABXVMBox.self)
    return vmBox.sync { $0.canPause }
}

func vmCanResume(_ box: UnsafeMutableRawPointer) -> Bool {
    let vmBox = abxBorrow(box, as: ABXVMBox.self)
    return vmBox.sync { $0.canResume }
}

func vmRequestStop(
    _ box: UnsafeMutableRawPointer,
    _ errorOut: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
) -> Bool {
    let vmBox = abxBorrow(box, as: ABXVMBox.self)
    return vmBox.sync { vm in
        guard vm.canRequestStop else {
            errorOut?.pointee = abxStrdup("VM cannot request stop in state \(vm.state.rawValue)")
            return false
        }
        do {
            try vm.requestStop()
            return true
        } catch {
            errorOut?.pointee = abxErrorString(error)
            return false
        }
    }
}

func vmStart(
    _ box: UnsafeMutableRawPointer,
    _ actualStateOut: UnsafeMutablePointer<Int64>?,
    _ ctx: UnsafeMutableRawPointer?,
    _ callback: @escaping ABXStateCallback
) -> Bool {
    let vmBox = abxBorrow(box, as: ABXVMBox.self)
    return vmBox.sync { vm in
        guard vm.canStart else {
            actualStateOut?.pointee = Int64(vm.state.rawValue)
            return false
        }
        vm.start { result in
            switch result {
            case .success:
                callback(ctx, nil)
            case .failure(let error):
                callback(ctx, abxErrorString(error))
            }
        }
        return true
    }
}

func vmStop(
    _ box: UnsafeMutableRawPointer,
    _ actualStateOut: UnsafeMutablePointer<Int64>?,
    _ ctx: UnsafeMutableRawPointer?,
    _ callback: @escaping ABXStateCallback
) -> Bool {
    let vmBox = abxBorrow(box, as: ABXVMBox.self)
    return vmBox.sync { vm in
        guard vm.canStop else {
            actualStateOut?.pointee = Int64(vm.state.rawValue)
            return false
        }
        vm.stop { error in
            if let error {
                callback(ctx, abxErrorString(error))
            } else {
                callback(ctx, nil)
            }
        }
        return true
    }
}

func vmPause(
    _ box: UnsafeMutableRawPointer,
    _ actualStateOut: UnsafeMutablePointer<Int64>?,
    _ ctx: UnsafeMutableRawPointer?,
    _ callback: @escaping ABXStateCallback
) -> Bool {
    let vmBox = abxBorrow(box, as: ABXVMBox.self)
    return vmBox.sync { vm in
        guard vm.canPause else {
            actualStateOut?.pointee = Int64(vm.state.rawValue)
            return false
        }
        vm.pause { result in
            switch result {
            case .success:
                callback(ctx, nil)
            case .failure(let error):
                callback(ctx, abxErrorString(error))
            }
        }
        return true
    }
}

func vmResume(
    _ box: UnsafeMutableRawPointer,
    _ actualStateOut: UnsafeMutablePointer<Int64>?,
    _ ctx: UnsafeMutableRawPointer?,
    _ callback: @escaping ABXStateCallback
) -> Bool {
    let vmBox = abxBorrow(box, as: ABXVMBox.self)
    return vmBox.sync { vm in
        guard vm.canResume else {
            actualStateOut?.pointee = Int64(vm.state.rawValue)
            return false
        }
        vm.resume { result in
            switch result {
            case .success:
                callback(ctx, nil)
            case .failure(let error):
                callback(ctx, abxErrorString(error))
            }
        }
        return true
    }
}

/// Saves a paused VM's state to `path` (macOS 14+).
func vmSaveState(
    _ box: UnsafeMutableRawPointer,
    _ path: UnsafePointer<CChar>,
    _ actualStateOut: UnsafeMutablePointer<Int64>?,
    _ ctx: UnsafeMutableRawPointer?,
    _ callback: @escaping ABXStateCallback
) -> Bool {
    guard #available(macOS 14.0, *) else {
        callback(ctx, abxStrdup("save/restore requires macOS 14"))
        return true
    }
    let url = URL(fileURLWithPath: String(cString: path))
    let vmBox = abxBorrow(box, as: ABXVMBox.self)
    return vmBox.sync { vm in
        guard vm.state == .paused else {
            actualStateOut?.pointee = Int64(vm.state.rawValue)
            return false
        }
        vm.saveMachineStateTo(url: url) { error in
            callback(ctx, error.flatMap(abxErrorString))
        }
        return true
    }
}

/// Restores a stopped VM from the state at `path`; the VM is left paused
/// (macOS 14+).
func vmRestoreState(
    _ box: UnsafeMutableRawPointer,
    _ path: UnsafePointer<CChar>,
    _ actualStateOut: UnsafeMutablePointer<Int64>?,
    _ ctx: UnsafeMutableRawPointer?,
    _ callback: @escaping ABXStateCallback
) -> Bool {
    guard #available(macOS 14.0, *) else {
        callback(ctx, abxStrdup("save/restore requires macOS 14"))
        return true
    }
    let url = URL(fileURLWithPath: String(cString: path))
    let vmBox = abxBorrow(box, as: ABXVMBox.self)
    return vmBox.sync { vm in
        guard vm.state == .stopped else {
            actualStateOut?.pointee = Int64(vm.state.rawValue)
            return false
        }
        vm.restoreMachineStateFrom(url: url) { error in
            callback(ctx, error.flatMap(abxErrorString))
        }
        return true
    }
}

func vmSocketDeviceCount(_ box: UnsafeMutableRawPointer) -> UInt64 {
    let vmBox = abxBorrow(box, as: ABXVMBox.self)
    return vmBox.sync { UInt64($0.socketDevices.count) }
}

func vmSocketDeviceAt(
    _ box: UnsafeMutableRawPointer, _ index: UInt64
) -> UnsafeMutableRawPointer? {
    let vmBox = abxBorrow(box, as: ABXVMBox.self)
    return vmBox.sync { vm in
        guard let device = vm.socketDevices[safe: Int(index)] as? VZVirtioSocketDevice else {
            return nil
        }
        return abxRetainedHandle(
            ABXSocketDeviceBox(queue: vmBox.queue, queueToken: vmBox.queueToken) { device }
        )
    }
}

func vmBalloonCount(_ box: UnsafeMutableRawPointer) -> UInt64 {
    let vmBox = abxBorrow(box, as: ABXVMBox.self)
    return vmBox.sync { UInt64($0.memoryBalloonDevices.count) }
}

func vmBalloonAt(_ box: UnsafeMutableRawPointer, _ index: UInt64) -> UnsafeMutableRawPointer? {
    let vmBox = abxBorrow(box, as: ABXVMBox.self)
    return vmBox.sync { vm in
        guard let device = vm.memoryBalloonDevices[safe: Int(index)] else { return nil }
        return abxRetainedHandle(
            ABXBalloonBox(queue: vmBox.queue, queueToken: vmBox.queueToken) { device }
        )
    }
}

func balloonTarget(_ box: UnsafeMutableRawPointer) -> UInt64 {
    let balloonBox = abxBorrow(box, as: ABXBalloonBox.self)
    return balloonBox.sync { rawDevice in
        guard let device = rawDevice as? VZVirtioTraditionalMemoryBalloonDevice else {
            return 0
        }
        return device.targetVirtualMachineMemorySize
    }
}

func balloonSetTarget(_ box: UnsafeMutableRawPointer, _ bytes: UInt64) {
    let balloonBox = abxBorrow(box, as: ABXBalloonBox.self)
    balloonBox.sync { rawDevice in
        guard let device = rawDevice as? VZVirtioTraditionalMemoryBalloonDevice else {
            return
        }
        device.targetVirtualMachineMemorySize = bytes
    }
}

extension Array {
    /// Bounds-checked subscript: nil instead of a trap on out-of-range.
    fileprivate subscript(safe index: Int) -> Element? {
        indices.contains(index) ? self[index] : nil
    }
}
