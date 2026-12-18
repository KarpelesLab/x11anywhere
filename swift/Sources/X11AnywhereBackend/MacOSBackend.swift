// MacOSBackend.swift - Swift wrapper for macOS Cocoa/Core Graphics operations
// Exposes C API for Rust FFI

import Cocoa
import Foundation
import ImageIO
import QuartzCore

// MARK: - C API Types

/// Opaque handle to a Swift backend instance
public typealias BackendHandle = UnsafeMutableRawPointer

/// Opaque handle to a window
public typealias WindowHandle = UnsafeMutableRawPointer

/// Opaque handle to a graphics context (pixmap)
public typealias ContextHandle = UnsafeMutableRawPointer

/// Result codes
public enum BackendResult: Int32 {
    case success = 0
    case error = 1
}

// MARK: - Application Delegate

class X11AppDelegate: NSObject, NSApplicationDelegate {
    static let shared = X11AppDelegate()
    private var eventMonitor: Any?

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSLog("X11AppDelegate: applicationDidFinishLaunching")

        // Add local event monitor to debug mouse/keyboard events
        eventMonitor = NSEvent.addLocalMonitorForEvents(matching: [.leftMouseDown, .rightMouseDown, .keyDown]) { event in
            NSLog("LocalEventMonitor: type=\(event.type.rawValue), window=\(event.window?.title ?? "nil")")
            return event
        }
    }

    func applicationWillTerminate(_ notification: Notification) {
        NSLog("X11AppDelegate: applicationWillTerminate")
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        // Don't quit when windows are closed
        return false
    }
}

// MARK: - Event Queue for X11 Events

/// Structure representing an X11 event queued from NSView handlers
struct X11QueuedEvent {
    var type: Int32       // X11 event type
    var windowId: Int32   // Backend window ID
    var x: Int32          // X coordinate
    var y: Int32          // Y coordinate
    var width: Int32      // Width (for configure events)
    var height: Int32     // Height (for configure events)
    var keycode: Int32    // Key code
    var button: Int32     // Mouse button
    var state: Int32      // Modifier state
    var time: Int32       // Event timestamp in milliseconds
}

/// Global event queue that NSViews can write to and poll_event can read from
/// Access must be synchronized since NSViews run on main thread and poll_event may be called from worker thread
class X11EventQueue {
    static let shared = X11EventQueue()

    private var events: [X11QueuedEvent] = []
    private let lock = NSLock()

    func enqueue(_ event: X11QueuedEvent) {
        lock.lock()
        defer { lock.unlock() }
        events.append(event)
        NSLog("X11EventQueue: enqueued event type=\(event.type), window=\(event.windowId), x=\(event.x), y=\(event.y), keycode=\(event.keycode)")
    }

    func dequeue() -> X11QueuedEvent? {
        lock.lock()
        defer { lock.unlock() }
        if events.isEmpty {
            return nil
        }
        return events.removeFirst()
    }

    var isEmpty: Bool {
        lock.lock()
        defer { lock.unlock() }
        return events.isEmpty
    }
}

// MARK: - Backing Buffer Storage

class X11BackingBuffer {
    var context: CGContext?
    var width: Int
    var height: Int

    init(width: Int, height: Int) {
        self.width = max(width, 1)
        self.height = max(height, 1)

        // Create a bitmap context for our backing store
        // Use premultipliedLast (RGBA) with byte order 32 Big for consistent cross-platform layout
        // This gives us RGBA in memory: R at offset 0, G at 1, B at 2, A at 3
        let colorSpace = CGColorSpaceCreateDeviceRGB()
        let bitmapInfo = CGImageAlphaInfo.premultipliedLast.rawValue | CGBitmapInfo.byteOrder32Big.rawValue

        if let ctx = CGContext(data: nil,
                               width: self.width,
                               height: self.height,
                               bitsPerComponent: 8,
                               bytesPerRow: self.width * 4,
                               space: colorSpace,
                               bitmapInfo: bitmapInfo) {
            // No CTM flip here - X11 draws with Y=0 at top, which means row 0 is at top
            // The flip will happen in the draw() method when displaying

            // Fill with white background
            ctx.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
            ctx.fill(CGRect(x: 0, y: 0, width: self.width, height: self.height))
            self.context = ctx
        }
    }

    func makeNSImage() -> NSImage? {
        guard let cgImage = context?.makeImage() else { return nil }
        return NSImage(cgImage: cgImage, size: NSSize(width: width, height: height))
    }
}

// MARK: - Custom View that draws buffer content directly

class X11ContentView: NSView {
    var buffer: X11BackingBuffer?
    /// Immutable image of the buffer that draw() shows. The buffer's
    /// CGContext is drawn into by the request thread, so the main thread
    /// must not read it (makeImage while another thread draws crashed in
    /// CGBitmapContextCreateImage): snapshots are taken on the drawing
    /// thread, or on the main thread while the drawing thread waits for it
    /// (DispatchQueue.main.sync / flush). Main thread only.
    var snapshot: CGImage?
    var windowId: Int32 = 0  // Backend window ID for event routing
    /// SHAPE: visible part of the window (bounding ∩ clip) as a grayscale
    /// mask in the buffer's orientation (white = visible); nil = unshaped
    var shapeMask: CGImage?
    /// SHAPE: regions (X11 coordinates) that must all contain a point for
    /// the window to take pointer input there (bounding, input); empty = all
    var inputRegions: [[CGRect]] = []
    private var trackingArea: NSTrackingArea?

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        setupTrackingArea()
    }

    required init?(coder: NSCoder) {
        super.init(coder: coder)
        setupTrackingArea()
    }

    private func setupTrackingArea() {
        let options: NSTrackingArea.Options = [
            .mouseEnteredAndExited,
            .mouseMoved,
            .activeAlways,
            .inVisibleRect
        ]
        trackingArea = NSTrackingArea(rect: bounds, options: options, owner: self, userInfo: nil)
        addTrackingArea(trackingArea!)
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        // Remove old tracking area and add a new one when the view resizes
        if let area = trackingArea {
            removeTrackingArea(area)
        }
        setupTrackingArea()
    }

    override var isFlipped: Bool { return true }

    // Accept keyboard events
    override var acceptsFirstResponder: Bool { return true }
    override var canBecomeKeyView: Bool { return true }

    /// Convert macOS keycode to X11 keycode
    /// X11 keycodes are typically offset by 8 from hardware scancodes
    private func macToX11Keycode(_ macKeycode: UInt16) -> Int32 {
        // macOS keycodes are similar to hardware scancodes
        // X11 keycodes = hardware scancode + 8
        return Int32(macKeycode) + 8
    }

    /// Get current modifier state as X11 modifier mask
    private func modifierState(from event: NSEvent) -> Int32 {
        var state: Int32 = 0
        let flags = event.modifierFlags

        if flags.contains(.shift) { state |= 1 }     // ShiftMask
        if flags.contains(.control) { state |= 4 }   // ControlMask
        if flags.contains(.option) { state |= 8 }    // Mod1Mask (Alt)
        if flags.contains(.command) { state |= 64 }  // Mod4Mask (Super)
        if flags.contains(.capsLock) { state |= 2 }  // LockMask

        return state
    }

    /// Convert macOS Y coordinate (origin at bottom-left) to X11 Y (origin at top-left)
    /// NOTE: Since isFlipped = true, coordinates from convert() are already in top-left origin,
    /// so we just cast to Int32 without flipping.
    private func convertY(_ macY: CGFloat) -> Int32 {
        // With isFlipped=true, Y is already correct (0 at top)
        return Int32(macY)
    }

    /// Get timestamp in milliseconds
    private func eventTime(_ event: NSEvent) -> Int32 {
        return Int32(event.timestamp * 1000)
    }

    override func keyDown(with event: NSEvent) {
        // Don't call super - we handle it ourselves and don't want the beep
        NSLog("X11ContentView.keyDown: keyCode=\(event.keyCode), chars=\(event.characters ?? "nil")")

        let queuedEvent = X11QueuedEvent(
            type: 2,  // X11 KeyPress
            windowId: windowId,
            x: 0, y: 0, width: 0, height: 0,
            keycode: macToX11Keycode(event.keyCode),
            button: 0,
            state: modifierState(from: event),
            time: eventTime(event)
        )
        X11EventQueue.shared.enqueue(queuedEvent)
    }

    override func keyUp(with event: NSEvent) {
        NSLog("X11ContentView.keyUp: keyCode=\(event.keyCode)")

        let queuedEvent = X11QueuedEvent(
            type: 3,  // X11 KeyRelease
            windowId: windowId,
            x: 0, y: 0, width: 0, height: 0,
            keycode: macToX11Keycode(event.keyCode),
            button: 0,
            state: modifierState(from: event),
            time: eventTime(event)
        )
        X11EventQueue.shared.enqueue(queuedEvent)
    }

    override func mouseDown(with event: NSEvent) {
        NSLog("X11ContentView.mouseDown: location=\(event.locationInWindow)")
        // Make sure we become first responder on click
        window?.makeFirstResponder(self)

        // locationInWindow is in window coordinates (Y=0 at bottom)
        // We need to convert to X11 coordinates (Y=0 at top)
        let loc = event.locationInWindow
        let x = Int32(loc.x)
        // Convert Y from bottom-up (macOS) to top-down (X11)
        let windowHeight = window?.contentView?.bounds.height ?? bounds.height
        let y = Int32(windowHeight - loc.y)

        let queuedEvent = X11QueuedEvent(
            type: 4,  // X11 ButtonPress
            windowId: windowId,
            x: x,
            y: y,
            width: 0, height: 0, keycode: 0,
            button: 1,  // Left button
            state: modifierState(from: event),
            time: eventTime(event)
        )
        X11EventQueue.shared.enqueue(queuedEvent)
    }

    override func mouseUp(with event: NSEvent) {
        NSLog("X11ContentView.mouseUp: location=\(event.locationInWindow)")

        let loc = event.locationInWindow
        let x = Int32(loc.x)
        let windowHeight = window?.contentView?.bounds.height ?? bounds.height
        let y = Int32(windowHeight - loc.y)

        let queuedEvent = X11QueuedEvent(
            type: 5,  // X11 ButtonRelease
            windowId: windowId,
            x: x,
            y: y,
            width: 0, height: 0, keycode: 0,
            button: 1,  // Left button
            state: modifierState(from: event),
            time: eventTime(event)
        )
        X11EventQueue.shared.enqueue(queuedEvent)
    }

    override func rightMouseDown(with event: NSEvent) {
        NSLog("X11ContentView.rightMouseDown: location=\(event.locationInWindow)")

        let loc = event.locationInWindow
        let x = Int32(loc.x)
        let windowHeight = window?.contentView?.bounds.height ?? bounds.height
        let y = Int32(windowHeight - loc.y)

        let queuedEvent = X11QueuedEvent(
            type: 4,  // X11 ButtonPress
            windowId: windowId,
            x: x,
            y: y,
            width: 0, height: 0, keycode: 0,
            button: 3,  // Right button
            state: modifierState(from: event),
            time: eventTime(event)
        )
        X11EventQueue.shared.enqueue(queuedEvent)
    }

    override func rightMouseUp(with event: NSEvent) {
        NSLog("X11ContentView.rightMouseUp: location=\(event.locationInWindow)")

        let loc = event.locationInWindow
        let x = Int32(loc.x)
        let windowHeight = window?.contentView?.bounds.height ?? bounds.height
        let y = Int32(windowHeight - loc.y)

        let queuedEvent = X11QueuedEvent(
            type: 5,  // X11 ButtonRelease
            windowId: windowId,
            x: x,
            y: y,
            width: 0, height: 0, keycode: 0,
            button: 3,  // Right button
            state: modifierState(from: event),
            time: eventTime(event)
        )
        X11EventQueue.shared.enqueue(queuedEvent)
    }

    override func mouseMoved(with event: NSEvent) {
        let loc = event.locationInWindow
        let x = Int32(loc.x)
        let windowHeight = window?.contentView?.bounds.height ?? bounds.height
        let y = Int32(windowHeight - loc.y)

        let queuedEvent = X11QueuedEvent(
            type: 6,  // X11 MotionNotify
            windowId: windowId,
            x: x,
            y: y,
            width: 0, height: 0, keycode: 0, button: 0,
            state: modifierState(from: event),
            time: eventTime(event)
        )
        X11EventQueue.shared.enqueue(queuedEvent)
    }

    override func mouseDragged(with event: NSEvent) {
        let loc = event.locationInWindow
        let x = Int32(loc.x)
        let windowHeight = window?.contentView?.bounds.height ?? bounds.height
        let y = Int32(windowHeight - loc.y)

        let queuedEvent = X11QueuedEvent(
            type: 6,  // X11 MotionNotify
            windowId: windowId,
            x: x,
            y: y,
            width: 0, height: 0, keycode: 0,
            button: 1,  // Left button held
            state: modifierState(from: event) | 256,  // Button1Mask
            time: eventTime(event)
        )
        X11EventQueue.shared.enqueue(queuedEvent)
    }

    override func mouseEntered(with event: NSEvent) {
        NSLog("X11ContentView.mouseEntered: windowId=\(windowId)")
        let loc = convert(event.locationInWindow, from: nil)
        let x = Int32(loc.x)
        let y = Int32(loc.y)  // Already flipped because isFlipped=true

        let queuedEvent = X11QueuedEvent(
            type: 10,  // X11 EnterNotify
            windowId: windowId,
            x: x,
            y: y,
            width: 0, height: 0, keycode: 0, button: 0,
            state: modifierState(from: event),
            time: eventTime(event)
        )
        X11EventQueue.shared.enqueue(queuedEvent)
    }

    override func mouseExited(with event: NSEvent) {
        NSLog("X11ContentView.mouseExited: windowId=\(windowId)")
        let loc = convert(event.locationInWindow, from: nil)
        let x = Int32(loc.x)
        let y = Int32(loc.y)  // Already flipped because isFlipped=true

        let queuedEvent = X11QueuedEvent(
            type: 11,  // X11 LeaveNotify
            windowId: windowId,
            x: x,
            y: y,
            width: 0, height: 0, keycode: 0, button: 0,
            state: modifierState(from: event),
            time: eventTime(event)
        )
        X11EventQueue.shared.enqueue(queuedEvent)
    }

    override func becomeFirstResponder() -> Bool {
        NSLog("X11ContentView.becomeFirstResponder: windowId=\(windowId)")
        // Use system uptime (like NSEvent.timestamp) to avoid overflow
        let time = Int32(truncatingIfNeeded: Int64(ProcessInfo.processInfo.systemUptime * 1000))
        let queuedEvent = X11QueuedEvent(
            type: 8,  // X11 FocusIn
            windowId: windowId,
            x: 0, y: 0, width: 0, height: 0,
            keycode: 0, button: 0, state: 0,
            time: time
        )
        X11EventQueue.shared.enqueue(queuedEvent)
        return super.becomeFirstResponder()
    }

    override func resignFirstResponder() -> Bool {
        NSLog("X11ContentView.resignFirstResponder: windowId=\(windowId)")
        // Use system uptime (like NSEvent.timestamp) to avoid overflow
        let time = Int32(truncatingIfNeeded: Int64(ProcessInfo.processInfo.systemUptime * 1000))
        let queuedEvent = X11QueuedEvent(
            type: 9,  // X11 FocusOut
            windowId: windowId,
            x: 0, y: 0, width: 0, height: 0,
            keycode: 0, button: 0, state: 0,
            time: time
        )
        X11EventQueue.shared.enqueue(queuedEvent)
        return super.resignFirstResponder()
    }

    override func draw(_ dirtyRect: NSRect) {
        super.draw(dirtyRect)

        guard let cgImage = self.snapshot else {
            return
        }

        guard let currentCtx = NSGraphicsContext.current?.cgContext else {
            return
        }

        // Get the title bar height by comparing window frame to content layout rect
        // contentLayoutRect excludes the title bar area
        var titleBarHeight: CGFloat = 0
        if let window = self.window {
            titleBarHeight = window.frame.height - window.contentLayoutRect.height
        }

        let imageWidth = CGFloat(cgImage.width)
        let imageHeight = CGFloat(cgImage.height)
        let imageRect = CGRect(x: 0, y: titleBarHeight, width: imageWidth, height: imageHeight)
        if let mask = shapeMask {
            // The mask goes through the same transform as the image
            currentCtx.saveGState()
            currentCtx.clip(to: imageRect, mask: mask)
            currentCtx.draw(cgImage, in: imageRect)
            currentCtx.restoreGState()
        } else {
            currentCtx.draw(cgImage, in: imageRect)
        }
    }

    /// SHAPE input region: no pointer input outside it
    override func hitTest(_ point: NSPoint) -> NSView? {
        if !inputRegions.isEmpty {
            let local = convert(point, from: superview)
            for region in inputRegions where !region.contains(where: { $0.contains(local) }) {
                return nil
            }
        }
        return super.hitTest(point)
    }

    /// Snapshot the buffer and redisplay. Only while the drawing thread
    /// waits for the main thread (see `snapshot`).
    func updateContents() {
        guard let buffer = self.buffer, let ctx = buffer.context, let cgImage = ctx.makeImage() else {
            NSLog("X11ContentView.updateContents: no CGImage available, buffer=\(self.buffer != nil)")
            return
        }
        show(cgImage)
    }

    /// Display a snapshot of the buffer. Main thread only.
    func show(_ image: CGImage) {
        self.snapshot = image
        // Mark view as needing redraw and force immediate display
        self.setNeedsDisplay(self.bounds)
        self.displayIfNeeded()
    }
}

// MARK: - Backend Class

class MacOSBackendImpl {
    var windows: [Int: NSWindow] = [:]
    var windowContentViews: [Int: X11ContentView] = [:]
    var windowBuffers: [Int: X11BackingBuffer] = [:]
    var contexts: [Int: CGContext] = [:]
    var pixmapSizes: [Int: (Int, Int)] = [:]  // Pixmap dimensions for coordinate conversion
    var cursors: [Int: NSCursor] = [:]
    var windowCursors: [Int: NSCursor] = [:]  // Per-window cursor
    var bitmapCursors: [Int: X11BitmapCursor] = [:]  // Pixmap cursors (for RecolorCursor)
    var cursorHidden = false  // NSCursor.hide() in effect (XFIXES HideCursor); main thread only
    var gc = X11GCState()  // GC for the next drawing operation (set via macos_backend_set_gc)
    var fonts: [UInt32: CTFont] = [:]  // X11 font id -> Core Text font (macos_backend_open_font)
    var defaultFont: CTFont? = nil  // `fixed` equivalent, created on first use
    var nextId: Int = 1
    var screenWidth: Int = 1920  // Default fallback
    var screenHeight: Int = 1080 // Default fallback
    var screenWidthMM: Int = 508
    var screenHeightMM: Int = 285

    init() {
        // Initialize NSApplication on main thread
        if Thread.isMainThread {
            initializeOnMainThread()
        } else {
            DispatchQueue.main.sync {
                self.initializeOnMainThread()
            }
        }
    }

    private func initializeOnMainThread() {
        let app = NSApplication.shared
        app.setActivationPolicy(.regular)

        // Set up a delegate to track events
        if app.delegate == nil {
            app.delegate = X11AppDelegate.shared
            NSLog("initializeOnMainThread: set app delegate")
        }

        // Finish launching the application so it can receive events
        if !app.isRunning {
            app.finishLaunching()
            NSLog("initializeOnMainThread: called finishLaunching()")
        }

        // Activate the app to bring it to front and allow it to receive events
        app.activate(ignoringOtherApps: true)
        NSLog("initializeOnMainThread: activated app")

        // Get screen dimensions
        if let screen = NSScreen.main {
            let frame = screen.frame
            screenWidth = Int(frame.width)
            screenHeight = Int(frame.height)

            // Estimate physical size (72 DPI base * backing scale)
            let backingScale = screen.backingScaleFactor
            let dpi = 72.0 * backingScale
            screenWidthMM = Int(Double(screenWidth) * 25.4 / dpi)
            screenHeightMM = Int(Double(screenHeight) * 25.4 / dpi)
        }
        // If NSScreen.main is nil, we keep the default values (1920x1080)
    }

    func createWindow(x: Int, y: Int, width: Int, height: Int) -> Int {
        var windowId = 0
        DispatchQueue.main.sync {
            let id = self.nextId
            self.nextId += 1

            // Convert Y coordinate (X11 top-left to macOS bottom-left)
            let flippedY = self.screenHeight - y - height

            NSLog("createWindow: id=\(id), x=\(x), y=\(y) (flipped=\(flippedY)), size=\(width)x\(height), screen=\(self.screenWidth)x\(self.screenHeight)")

            let rect = NSRect(x: CGFloat(x), y: CGFloat(flippedY),
                            width: CGFloat(width), height: CGFloat(height))

            let styleMask: NSWindow.StyleMask = [.titled, .closable, .miniaturizable, .resizable]
            let window = NSWindow(contentRect: rect,
                                styleMask: styleMask,
                                backing: .buffered,
                                defer: false)

            window.title = "X11 Window"
            window.backgroundColor = .white

            // Create backing buffer and content view
            let buffer = X11BackingBuffer(width: width, height: height)
            let contentView = X11ContentView(frame: NSRect(x: 0, y: 0, width: CGFloat(width), height: CGFloat(height)))
            contentView.buffer = buffer
            contentView.windowId = Int32(id)  // Set the window ID for event routing

            window.contentView = contentView

            self.windows[id] = window
            self.windowContentViews[id] = contentView
            self.windowBuffers[id] = buffer
            windowId = id

            NSLog("createWindow: created window \(id), buffer context: \(buffer.context != nil)")
        }
        return windowId
    }

    func destroyWindow(id: Int) {
        NSLog("destroyWindow: id=\(id)")
        DispatchQueue.main.sync {
            self.windowContentViews.removeValue(forKey: id)
            self.windowBuffers.removeValue(forKey: id)
            self.windowShapes.removeValue(forKey: id)
            if let window = self.windows.removeValue(forKey: id) {
                NSLog("destroyWindow: closing window \(id)")
                // Use orderOut instead of close to prevent app termination
                // when last window closes
                window.orderOut(nil)
                NSLog("destroyWindow: window closed")
            } else {
                NSLog("destroyWindow: window \(id) not found in windows dict")
            }
        }
    }

    func mapWindow(id: Int) {
        DispatchQueue.main.sync {
            NSLog("mapWindow: id=\(id)")
            if let window = self.windows[id] {
                // Normal window level - can go behind other windows
                window.level = .normal

                // Activate the app and show the window
                NSApplication.shared.activate(ignoringOtherApps: true)

                // Show the window
                window.makeKeyAndOrderFront(nil)

                NSLog("mapWindow: window frame=\(window.frame), isVisible=\(window.isVisible)")

                // Update the content view with the current buffer content
                if let contentView = self.windowContentViews[id] {
                    contentView.updateContents()
                    // Make content view first responder for keyboard events
                    window.makeFirstResponder(contentView)
                    NSLog("mapWindow: updated contentView, buffer context: \(contentView.buffer?.context != nil), firstResponder: \(window.firstResponder === contentView)")
                }
                window.display()

                // Pump the run loop to process window display
                for _ in 0..<10 {
                    RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.02))
                }
                NSLog("mapWindow: done, isVisible=\(window.isVisible)")
            } else {
                NSLog("mapWindow: ERROR - window \(id) not found!")
            }
        }
    }

    func unmapWindow(id: Int) {
        DispatchQueue.main.sync {
            if let window = self.windows[id] {
                window.orderOut(nil)
            }
        }
    }

    func configureWindow(id: Int, x: Int, y: Int, width: Int, height: Int) {
        DispatchQueue.main.sync {
            if let window = self.windows[id] {
                let flippedY = self.screenHeight - y - height
                let rect = NSRect(x: CGFloat(x), y: CGFloat(flippedY),
                                width: CGFloat(width), height: CGFloat(height))
                window.setFrame(rect, display: true)

                // Resize the backing buffer if size changed
                if let oldBuffer = self.windowBuffers[id],
                   (oldBuffer.width != width || oldBuffer.height != height) {
                    NSLog("configureWindow: resizing buffer from \(oldBuffer.width)x\(oldBuffer.height) to \(width)x\(height)")

                    // Create new buffer with new size (starts with white background)
                    // Don't copy old content - X11 semantics require client to redraw
                    // after receiving ConfigureNotify/Expose events
                    let newBuffer = X11BackingBuffer(width: width, height: height)
                    self.windowBuffers[id] = newBuffer

                    // Update content view with new buffer
                    if let contentView = self.windowContentViews[id] {
                        contentView.buffer = newBuffer
                        contentView.frame = NSRect(x: 0, y: 0, width: CGFloat(width), height: CGFloat(height))
                        // The shape mask has the buffer's size
                        if self.windowShapes[id] != nil {
                            self.applyWindowShape(id: id)
                        }
                        contentView.updateContents()
                    }
                }
            }
        }
    }

    func raiseWindow(id: Int) {
        DispatchQueue.main.sync {
            if let window = self.windows[id] {
                window.orderFront(nil)
            }
        }
    }

    func lowerWindow(id: Int) {
        DispatchQueue.main.sync {
            if let window = self.windows[id] {
                window.orderBack(nil)
            }
        }
    }

    func setWindowTitle(id: Int, title: String) {
        DispatchQueue.main.sync {
            if let window = self.windows[id] {
                window.title = title
            }
        }
    }

    /// SHAPE regions per window: kind (0 bounding, 1 clip, 2 input) -> rects
    var windowShapes: [Int: [Int: [CGRect]]] = [:]

    /// Set one SHAPE region of a window (nil removes it) and update the
    /// window: non-opaque with a clear background and a masked content view
    /// while shaped. Main thread only.
    func setWindowShape(id: Int, kind: Int, rects: [CGRect]?) {
        var shapes = windowShapes[id] ?? [:]
        shapes[kind] = rects
        windowShapes[id] = shapes.isEmpty ? nil : shapes
        applyWindowShape(id: id)
    }

    /// Apply the stored SHAPE regions of a window. Main thread only.
    func applyWindowShape(id: Int) {
        let shapes = windowShapes[id] ?? [:]
        guard let window = windows[id], let view = windowContentViews[id] else { return }
        let bounding = shapes[0]
        let clip = shapes[1]
        if bounding == nil && clip == nil {
            view.shapeMask = nil
            window.isOpaque = true
            window.backgroundColor = .white
        } else if let buffer = view.buffer {
            let gray = CGColorSpaceCreateDeviceGray()
            if let mask = CGContext(data: nil, width: buffer.width, height: buffer.height,
                                    bitsPerComponent: 8, bytesPerRow: buffer.width,
                                    space: gray, bitmapInfo: CGImageAlphaInfo.none.rawValue) {
                // Same coordinates as the drawing into the backing buffer
                mask.setFillColor(gray: 0, alpha: 1)
                mask.fill(CGRect(x: 0, y: 0, width: buffer.width, height: buffer.height))
                if let clip = clip {
                    mask.clip(to: clip)
                }
                mask.setFillColor(gray: 1, alpha: 1)
                if let bounding = bounding {
                    mask.fill(bounding)
                } else {
                    mask.fill(CGRect(x: 0, y: 0, width: buffer.width, height: buffer.height))
                }
                view.shapeMask = mask.makeImage()
            }
            window.isOpaque = false
            window.backgroundColor = .clear
        }
        view.inputRegions = [bounding, shapes[2]].compactMap { $0 }
        view.needsDisplay = true
        window.invalidateShadow()
    }

    func getWindowContext(id: Int) -> CGContext? {
        // Return the backing context from our buffer
        return self.windowBuffers[id]?.context
    }

    /// After drawing into a window's buffer (on the request thread):
    /// snapshot it here, where it cannot be drawn into concurrently, and
    /// show the snapshot on the main thread asynchronously (not blocking
    /// the request thread; async also avoids a deadlock with the main
    /// thread's run loop)
    func releaseWindowContext(id: Int) {
        guard let buffer = self.windowBuffers[id], let context = buffer.context,
              let cgImage = context.makeImage() else { return }
        DispatchQueue.main.async { [weak self] in
            guard let self = self else { return }
            // Skip a snapshot of a buffer replaced (resized) meanwhile
            if let contentView = self.windowContentViews[id], contentView.buffer === buffer {
                contentView.show(cgImage)
            }
        }
    }

    func createPixmap(width: Int, height: Int) -> Int {
        let id = self.nextId
        self.nextId += 1

        let colorSpace = CGColorSpaceCreateDeviceRGB()
        let bitmapInfo = CGImageAlphaInfo.premultipliedLast.rawValue | CGBitmapInfo.byteOrder32Big.rawValue

        if let context = CGContext(data: nil,
                                   width: width,
                                   height: height,
                                   bitsPerComponent: 8,
                                   bytesPerRow: width * 4,
                                   space: colorSpace,
                                   bitmapInfo: bitmapInfo) {
            // Apply the same coordinate transformation as windows:
            // Flip Y-axis so X11 coordinates (Y=0 at top) work correctly
            context.translateBy(x: 0, y: CGFloat(height))
            context.scaleBy(x: 1.0, y: -1.0)

            // Fill with white background (same as windows)
            context.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
            context.fill(CGRect(x: 0, y: 0, width: width, height: height))

            self.contexts[id] = context
            self.pixmapSizes[id] = (width, height)
            return id
        }
        return 0
    }

    func getPixmapContext(id: Int) -> CGContext? {
        return self.contexts[id]
    }

    func freePixmap(id: Int) {
        self.contexts.removeValue(forKey: id)
        self.pixmapSizes.removeValue(forKey: id)
    }
}

// MARK: - C API Implementation

@_cdecl("macos_backend_create")
public func macos_backend_create() -> BackendHandle {
    // Debug: write to a file to confirm this function is called
    let debugPath = "/tmp/x11anywhere_debug.log"
    let debugMsg = "macos_backend_create: called at \(Date())\n"
    if let data = debugMsg.data(using: .utf8) {
        if FileManager.default.fileExists(atPath: debugPath) {
            if let fileHandle = FileHandle(forWritingAtPath: debugPath) {
                fileHandle.seekToEndOfFile()
                fileHandle.write(data)
                fileHandle.closeFile()
            }
        } else {
            FileManager.default.createFile(atPath: debugPath, contents: data, attributes: nil)
        }
    }
    NSLog("macos_backend_create: called")

    let backend = MacOSBackendImpl()

    // Debug: log screen info
    let msg2 = "macos_backend_create: backend created, screen=\(backend.screenWidth)x\(backend.screenHeight)\n"
    if let data = msg2.data(using: .utf8) {
        if let fileHandle = FileHandle(forWritingAtPath: debugPath) {
            fileHandle.seekToEndOfFile()
            fileHandle.write(data)
            fileHandle.closeFile()
        }
    }
    NSLog("macos_backend_create: backend created, screen=\(backend.screenWidth)x\(backend.screenHeight)")

    return Unmanaged.passRetained(backend).toOpaque()
}

@_cdecl("macos_backend_destroy")
public func macos_backend_destroy(_ handle: BackendHandle) {
    Unmanaged<MacOSBackendImpl>.fromOpaque(handle).release()
}

@_cdecl("macos_backend_get_screen_info")
public func macos_backend_get_screen_info(_ handle: BackendHandle,
                                         width: UnsafeMutablePointer<Int32>,
                                         height: UnsafeMutablePointer<Int32>,
                                         widthMM: UnsafeMutablePointer<Int32>,
                                         heightMM: UnsafeMutablePointer<Int32>) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    width.pointee = Int32(backend.screenWidth)
    height.pointee = Int32(backend.screenHeight)
    widthMM.pointee = Int32(backend.screenWidthMM)
    heightMM.pointee = Int32(backend.screenHeightMM)
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_create_window")
public func macos_backend_create_window(_ handle: BackendHandle,
                                       x: Int32, y: Int32,
                                       width: Int32, height: Int32) -> Int32 {
    // Debug logging
    let debugPath = "/tmp/x11anywhere_debug.log"
    let msg = "macos_backend_create_window: x=\(x), y=\(y), width=\(width), height=\(height)\n"
    if let data = msg.data(using: .utf8) {
        if let fileHandle = FileHandle(forWritingAtPath: debugPath) {
            fileHandle.seekToEndOfFile()
            fileHandle.write(data)
            fileHandle.closeFile()
        }
    }
    NSLog("macos_backend_create_window: x=\(x), y=\(y), width=\(width), height=\(height)")

    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    let windowId = Int32(backend.createWindow(x: Int(x), y: Int(y), width: Int(width), height: Int(height)))

    let msg2 = "macos_backend_create_window: created window id=\(windowId)\n"
    if let data = msg2.data(using: .utf8) {
        if let fileHandle = FileHandle(forWritingAtPath: debugPath) {
            fileHandle.seekToEndOfFile()
            fileHandle.write(data)
            fileHandle.closeFile()
        }
    }

    return windowId
}

@_cdecl("macos_backend_destroy_window")
public func macos_backend_destroy_window(_ handle: BackendHandle, windowId: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    backend.destroyWindow(id: Int(windowId))
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_map_window")
public func macos_backend_map_window(_ handle: BackendHandle, windowId: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    backend.mapWindow(id: Int(windowId))
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_unmap_window")
public func macos_backend_unmap_window(_ handle: BackendHandle, windowId: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    backend.unmapWindow(id: Int(windowId))
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_configure_window")
public func macos_backend_configure_window(_ handle: BackendHandle, windowId: Int32,
                                          x: Int32, y: Int32,
                                          width: Int32, height: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    backend.configureWindow(id: Int(windowId), x: Int(x), y: Int(y),
                           width: Int(width), height: Int(height))
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_raise_window")
public func macos_backend_raise_window(_ handle: BackendHandle, windowId: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    backend.raiseWindow(id: Int(windowId))
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_lower_window")
public func macos_backend_lower_window(_ handle: BackendHandle, windowId: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    backend.lowerWindow(id: Int(windowId))
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_set_window_title")
public func macos_backend_set_window_title(_ handle: BackendHandle, windowId: Int32,
                                          title: UnsafePointer<CChar>) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    let titleStr = String(cString: title)
    backend.setWindowTitle(id: Int(windowId), title: titleStr)
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_create_pixmap")
public func macos_backend_create_pixmap(_ handle: BackendHandle,
                                       width: Int32, height: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    return Int32(backend.createPixmap(width: Int(width), height: Int(height)))
}

@_cdecl("macos_backend_free_pixmap")
public func macos_backend_free_pixmap(_ handle: BackendHandle, pixmapId: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    backend.freePixmap(id: Int(pixmapId))
    return BackendResult.success.rawValue
}

// MARK: - X11 Graphics Context

/// Number of Int32 values in the packed GC passed to macos_backend_set_gc.
/// Layout (must match `MacOSBackend::set_gc` in src/backend/macos.rs):
///  0 function (X11 GXxxx code 0-15)   1 plane mask (bit pattern)
///  2 foreground (0xRRGGBB)            3 background (0xRRGGBB)
///  4 line width                       5 line style (0 Solid, 1 OnOffDash, 2 DoubleDash)
///  6 cap style (0 NotLast, 1 Butt, 2 Round, 3 Projecting)
///  7 join style (0 Miter, 1 Round, 2 Bevel)
///  8 fill style (0 Solid, 1 Tiled, 2 Stippled, 3 OpaqueStippled)
///  9 fill rule (0 EvenOdd, 1 Winding) 10 arc mode (0 Chord, 1 PieSlice)
/// 11 tile pixmap id (0 = none)        12 stipple pixmap id (0 = none)
/// 13 tile/stipple x origin            14 tile/stipple y origin
/// 15 clip x origin                    16 clip y origin
/// 17 clip mask pixmap id (0 = none)   18 clip rectangles present (0/1)
/// 19 dash offset
/// Origins and clip rectangles are already in drawable (buffer) coordinates.
let kX11GCValueCount = 20

struct X11GCState {
    var function: Int32 = 3
    var planeMask: UInt32 = 0xffff_ffff
    var foreground: UInt32 = 0
    var background: UInt32 = 0xffffff
    var lineWidth: Int32 = 0
    var lineStyle: Int32 = 0
    var capStyle: Int32 = 1
    var joinStyle: Int32 = 0
    var fillStyle: Int32 = 0
    var fillRule: Int32 = 0
    var arcMode: Int32 = 1
    var tile: Int = 0
    var stipple: Int = 0
    var tsX: Int = 0
    var tsY: Int = 0
    var clipX: Int = 0
    var clipY: Int = 0
    var clipMask: Int = 0
    /// nil = no rectangle clip; empty = clip everything
    var clipRects: [CGRect]? = nil
    var dashOffset: CGFloat = 0
    var dashes: [CGFloat] = [4, 4]
}

/// Device RGB colour space shared by all buffers, so pixel values are exact
let x11DeviceRGB = CGColorSpaceCreateDeviceRGB()

/// Bitmap layout of every backing buffer: RGBA bytes (R at offset 0)
let x11BufferBitmapInfo = CGImageAlphaInfo.premultipliedLast.rawValue | CGBitmapInfo.byteOrder32Big.rawValue

/// Convert an X11 pixel (0xRRGGBB) to a CGColor in the device RGB space
func x11Color(_ pixel: UInt32) -> CGColor {
    let components: [CGFloat] = [
        CGFloat((pixel >> 16) & 0xff) / 255.0,
        CGFloat((pixel >> 8) & 0xff) / 255.0,
        CGFloat(pixel & 0xff) / 255.0,
        1.0
    ]
    if let color = CGColor(colorSpace: x11DeviceRGB, components: components) {
        return color
    }
    return CGColor(red: components[0], green: components[1], blue: components[2], alpha: 1)
}

/// Apply an X11 GC function to source and destination pixels (24-bit).
/// Mirrors `apply_gc_function` in src/backend/trait.rs.
func x11ApplyFunction(_ function: Int32, _ src: UInt32, _ dst: UInt32) -> UInt32 {
    let result: UInt32
    switch function {
    case 0: result = 0                  // Clear
    case 1: result = src & dst          // And
    case 2: result = src & ~dst         // AndReverse
    case 3: result = src                // Copy
    case 4: result = ~src & dst         // AndInverted
    case 5: result = dst                // NoOp
    case 6: result = src ^ dst          // Xor
    case 7: result = src | dst          // Or
    case 8: result = ~(src | dst)       // Nor
    case 9: result = ~src ^ dst         // Equiv
    case 10: result = ~dst              // Invert
    case 11: result = src | ~dst        // OrReverse
    case 12: result = ~src              // CopyInverted
    case 13: result = ~src | dst        // OrInverted
    case 14: result = ~(src & dst)      // Nand
    case 15: result = 0xffff_ffff       // Set
    default: result = src
    }
    return result & 0x00ff_ffff
}

/// Non-negative modulo (for tile/stipple wrapping)
@inline(__always) func x11Mod(_ a: Int, _ n: Int) -> Int {
    let r = a % n
    return r < 0 ? r + n : r
}

@inline(__always) func x11ReadRGB(_ p: UnsafeMutablePointer<UInt8>, _ offset: Int) -> UInt32 {
    return (UInt32(p[offset]) << 16) | (UInt32(p[offset + 1]) << 8) | UInt32(p[offset + 2])
}

/// Maps between X11 drawable coordinates (the CG user space of a drawable's
/// context) and bitmap memory, using the context's CTM. Windows and pixmaps
/// use different CTMs (pixmaps are Y-flipped), so all pixel-level access goes
/// through this map to stay consistent with what CoreGraphics draws.
struct X11PixelMap {
    let toDevice: CGAffineTransform
    let toUser: CGAffineTransform
    let width: Int
    let height: Int
    let bytesPerRow: Int

    init(_ ctx: CGContext) {
        toDevice = ctx.ctm
        toUser = ctx.ctm.inverted()
        width = ctx.width
        height = ctx.height
        bytesPerRow = ctx.bytesPerRow
    }

    /// Byte offset of the pixel at X11 coordinates (x, y), or nil if outside
    func offset(x: Int, y: Int) -> Int? {
        let d = CGPoint(x: CGFloat(x) + 0.5, y: CGFloat(y) + 0.5).applying(toDevice)
        let col = Int(floor(d.x))
        let row = height - 1 - Int(floor(d.y))
        if col < 0 || col >= width || row < 0 || row >= height {
            return nil
        }
        return row * bytesPerRow + col * 4
    }

    /// X11 coordinates of the pixel stored at memory (col, row)
    func user(col: Int, row: Int) -> (Int, Int) {
        let u = CGPoint(x: CGFloat(col) + 0.5, y: CGFloat(height - row) - 0.5).applying(toUser)
        return (Int(floor(u.x)), Int(floor(u.y)))
    }
}

/// A drawable's pixels in X11 order (row 0 = top), as 0xRRGGBB values
struct X11PixelGrid {
    let width: Int
    let height: Int
    let pixels: [UInt32]

    @inline(__always) func pixel(_ x: Int, _ y: Int) -> UInt32 {
        return pixels[y * width + x]
    }
}

/// Read a rectangle of a drawable in X11 coordinates (pixels outside the
/// drawable read as 0)
func x11ReadRegion(_ ctx: CGContext, x: Int, y: Int, width: Int, height: Int) -> [UInt32] {
    var out = [UInt32](repeating: 0, count: max(width, 0) * max(height, 0))
    guard width > 0, height > 0, let data = ctx.data else { return out }
    let p = data.assumingMemoryBound(to: UInt8.self)
    let map = X11PixelMap(ctx)
    for j in 0..<height {
        for i in 0..<width {
            if let o = map.offset(x: x + i, y: y + j) {
                out[j * width + i] = x11ReadRGB(p, o)
            }
        }
    }
    return out
}

/// Create a CGImage (row 0 = top) from 32bpp little-endian BGRX pixel data
func x11ImageFromBGRX(_ bytes: Data, width: Int, height: Int) -> CGImage? {
    guard width > 0, height > 0, bytes.count >= width * height * 4,
          let provider = CGDataProvider(data: bytes as CFData) else {
        return nil
    }
    let info = CGBitmapInfo(rawValue: CGImageAlphaInfo.noneSkipFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue)
    return CGImage(width: width,
                   height: height,
                   bitsPerComponent: 8,
                   bitsPerPixel: 32,
                   bytesPerRow: width * 4,
                   space: x11DeviceRGB,
                   bitmapInfo: info,
                   provider: provider,
                   decode: nil,
                   shouldInterpolate: false,
                   intent: .defaultIntent)
}

/// Create a CGImage (row 0 = top) from 0xRRGGBB pixels
func x11ImageFromPixels(_ pixels: [UInt32], width: Int, height: Int) -> CGImage? {
    var bytes = Data(count: width * height * 4)
    bytes.withUnsafeMutableBytes { (raw: UnsafeMutableRawBufferPointer) -> Void in
        guard let base = raw.baseAddress else { return }
        let p = base.assumingMemoryBound(to: UInt8.self)
        for i in 0..<(width * height) {
            let px = pixels[i]
            p[i * 4] = UInt8(px & 0xff)
            p[i * 4 + 1] = UInt8((px >> 8) & 0xff)
            p[i * 4 + 2] = UInt8((px >> 16) & 0xff)
            p[i * 4 + 3] = 0xff
        }
    }
    return x11ImageFromBGRX(bytes, width: width, height: height)
}

/// Draw an image whose row 0 is the top at X11 position (x, y). The local flip
/// keeps the image upright in the X11 (Y-down) user space of any drawable.
func x11DrawImage(_ c: CGContext, _ image: CGImage, x: Int, y: Int) {
    c.saveGState()
    c.translateBy(x: CGFloat(x), y: CGFloat(y + image.height))
    c.scaleBy(x: 1.0, y: -1.0)
    c.interpolationQuality = .none
    c.draw(image, in: CGRect(x: 0, y: 0, width: image.width, height: image.height))
    c.restoreGState()
}

/// Build the path of an X11 arc (angles in 1/64 degree, counter-clockwise
/// from 3 o'clock). Filled arcs are closed as a pie slice or chord.
func x11ArcPath(x: Int32, y: Int32, width: Int32, height: Int32,
                angle1: Int32, angle2: Int32, filled: Bool, arcMode: Int32) -> CGPath {
    let rect = CGRect(x: CGFloat(x), y: CGFloat(y), width: CGFloat(width), height: CGFloat(height))
    let path = CGMutablePath()
    if abs(Int(angle2)) >= 360 * 64 {
        path.addEllipse(in: rect)
        return path
    }
    let cx = rect.midX
    let cy = rect.midY
    let transform = CGAffineTransform(translationX: cx, y: cy).scaledBy(x: rect.width / 2.0, y: rect.height / 2.0)
    // X11 angles run counter-clockwise on screen; user space is Y-down, so negate
    let start = -CGFloat(angle1) * CGFloat.pi / (180.0 * 64.0)
    let end = -CGFloat(Int(angle1) + Int(angle2)) * CGFloat.pi / (180.0 * 64.0)
    if filled && arcMode == 1 {
        path.move(to: CGPoint(x: cx, y: cy))
    }
    path.addArc(center: CGPoint.zero, radius: 1.0, startAngle: start, endAngle: end,
                clockwise: angle2 >= 0, transform: transform)
    if filled {
        path.closeSubpath()
    }
    return path
}

/// Saved bit pattern of a cursor created from pixmaps, kept for RecolorCursor
struct X11BitmapCursor {
    let width: Int
    let height: Int
    /// Source bits (true = foreground)
    let source: [Bool]
    /// Mask bits (true = visible)
    let mask: [Bool]
    let xHot: Int
    let yHot: Int
}

/// Bits of a depth-1 pixmap (any non-zero pixel is a 1 bit)
struct X11Bitmap {
    let width: Int
    let height: Int
    let bits: [Bool]
}

extension MacOSBackendImpl {
    func drawableContext(_ isWindow: Int32, _ drawableId: Int32) -> CGContext? {
        if isWindow != 0 {
            return getWindowContext(id: Int(drawableId))
        }
        return getPixmapContext(id: Int(drawableId))
    }

    func finishDraw(_ isWindow: Int32, _ drawableId: Int32) {
        if isWindow != 0 {
            releaseWindowContext(id: Int(drawableId))
        }
    }

    /// Snapshot a pixmap in X11 coordinates (for tiles, stipples, clip masks)
    func pixmapGrid(_ pixmapId: Int) -> X11PixelGrid? {
        guard pixmapId != 0, let ctx = getPixmapContext(id: pixmapId) else { return nil }
        let w = ctx.width
        let h = ctx.height
        guard w > 0, h > 0 else { return nil }
        return X11PixelGrid(width: w, height: h, pixels: x11ReadRegion(ctx, x: 0, y: 0, width: w, height: h))
    }

    func readBitmap(_ pixmapId: Int) -> X11Bitmap? {
        guard let grid = pixmapGrid(pixmapId) else { return nil }
        return X11Bitmap(width: grid.width, height: grid.height, bits: grid.pixels.map { $0 != 0 })
    }

    func applyClipRects(_ c: CGContext) {
        if let rects = gc.clipRects {
            c.clip(to: rects)
        }
    }

    /// Run one drawing operation honouring the current GC: clip rectangles,
    /// clip mask, function, plane mask and (if `usesFillStyle`) the fill style.
    ///
    /// `draw` issues plain CoreGraphics calls in X11 user space. Plain Copy
    /// with solid fill and no clip mask draws straight into the drawable;
    /// everything else renders aliased into a scratch buffer with the same
    /// CTM and is then combined pixel by pixel (read-modify-write) into the
    /// backing buffer, which is exact for every X11 raster op.
    /// `bounds` is the user-space bounding box of the operation (nil = whole drawable).
    func renderOp(_ ctx: CGContext, bounds: CGRect?, usesFillStyle: Bool, _ draw: (CGContext) -> Void) {
        if let rects = gc.clipRects, rects.isEmpty {
            return
        }
        if gc.function == 5 {
            return // NoOp
        }
        let planeMask = gc.planeMask & 0x00ff_ffff
        if planeMask == 0 {
            return
        }
        let patterned = usesFillStyle && gc.fillStyle != 0
        if gc.function == 3 && planeMask == 0x00ff_ffff && !patterned && gc.clipMask == 0 {
            ctx.saveGState()
            applyClipRects(ctx)
            draw(ctx)
            ctx.restoreGState()
            return
        }
        rasterOp(ctx, bounds: bounds, patterned: patterned, planeMask: planeMask, draw)
    }

    private func rasterOp(_ ctx: CGContext, bounds: CGRect?, patterned: Bool, planeMask: UInt32,
                          _ draw: (CGContext) -> Void) {
        let state = gc
        let width = ctx.width
        let height = ctx.height
        guard width > 0, height > 0, let dstData = ctx.data else { return }
        let dst = dstData.assumingMemoryBound(to: UInt8.self)
        let dstBytesPerRow = ctx.bytesPerRow

        // Device-space region touched by the operation
        let full = CGRect(x: 0, y: 0, width: width, height: height)
        var region = full
        if let b = bounds {
            // Generous pad: wide lines, square caps and miter joins reach past the path
            let pad = CGFloat(max(Int(state.lineWidth), 1)) * 6.0 + 2.0
            region = b.insetBy(dx: -pad, dy: -pad).applying(ctx.ctm).integral.intersection(full)
        }
        if region.isNull || region.isEmpty {
            return
        }

        guard let scratch = CGContext(data: nil,
                                      width: width,
                                      height: height,
                                      bitsPerComponent: 8,
                                      bytesPerRow: width * 4,
                                      space: x11DeviceRGB,
                                      bitmapInfo: x11BufferBitmapInfo),
              let scratchData = scratch.data else {
            return
        }
        scratch.clear(region)
        scratch.concatenate(ctx.ctm)
        scratch.setShouldAntialias(false)
        scratch.interpolationQuality = .none
        applyClipRects(scratch)
        draw(scratch)

        let src = scratchData.assumingMemoryBound(to: UInt8.self)
        let srcBytesPerRow = scratch.bytesPerRow
        let map = X11PixelMap(ctx)

        // Pattern and clip-mask sources, read once in X11 coordinates
        let tileGrid: X11PixelGrid? = (patterned && state.fillStyle == 1) ? pixmapGrid(state.tile) : nil
        let stippleGrid: X11PixelGrid? = (patterned && state.fillStyle >= 2) ? pixmapGrid(state.stipple) : nil
        let clipGrid: X11PixelGrid? = state.clipMask != 0 ? pixmapGrid(state.clipMask) : nil
        let needUser = tileGrid != nil || stippleGrid != nil || clipGrid != nil
        let fg = state.foreground & 0x00ff_ffff
        let bg = state.background & 0x00ff_ffff

        let minRow = height - Int(region.maxY)
        let maxRow = height - Int(region.minY)
        let minCol = Int(region.minX)
        let maxCol = Int(region.maxX)

        for row in minRow..<maxRow {
            for col in minCol..<maxCol {
                let so = row * srcBytesPerRow + col * 4
                if src[so + 3] < 128 {
                    continue
                }
                var srcPixel = x11ReadRGB(src, so)
                if needUser {
                    let (ux, uy) = map.user(col: col, row: row)
                    if let clip = clipGrid {
                        let cx = ux - state.clipX
                        let cy = uy - state.clipY
                        if cx < 0 || cy < 0 || cx >= clip.width || cy >= clip.height || clip.pixel(cx, cy) == 0 {
                            continue
                        }
                    }
                    if let tile = tileGrid {
                        srcPixel = tile.pixel(x11Mod(ux - state.tsX, tile.width), x11Mod(uy - state.tsY, tile.height))
                    } else if let stipple = stippleGrid {
                        let bit = stipple.pixel(x11Mod(ux - state.tsX, stipple.width),
                                                x11Mod(uy - state.tsY, stipple.height)) != 0
                        if bit {
                            srcPixel = fg
                        } else if state.fillStyle == 3 {
                            srcPixel = bg
                        } else {
                            continue
                        }
                    }
                }
                let o = row * dstBytesPerRow + col * 4
                let dstPixel = x11ReadRGB(dst, o)
                let combined = x11ApplyFunction(state.function, srcPixel, dstPixel)
                let result = (combined & planeMask) | (dstPixel & ~planeMask)
                dst[o] = UInt8((result >> 16) & 0xff)
                dst[o + 1] = UInt8((result >> 8) & 0xff)
                dst[o + 2] = UInt8(result & 0xff)
                dst[o + 3] = 0xff
            }
        }
    }

    /// Stroke a path with the GC line attributes (width, cap, join, dashes)
    func strokeX11Path(_ c: CGContext, _ path: CGPath) {
        let state = gc
        c.setLineWidth(state.lineWidth == 0 ? 1.0 : CGFloat(state.lineWidth))
        switch state.capStyle {
        case 2: c.setLineCap(.round)
        case 3: c.setLineCap(.square)
        default: c.setLineCap(.butt) // NotLast, Butt
        }
        switch state.joinStyle {
        case 1: c.setLineJoin(.round)
        case 2: c.setLineJoin(.bevel)
        default: c.setLineJoin(.miter)
        }
        if state.lineStyle == 2 {
            // DoubleDash: the gaps are drawn in the background colour
            c.setLineDash(phase: 0, lengths: [])
            c.setStrokeColor(x11Color(state.background))
            c.addPath(path)
            c.strokePath()
        }
        if state.lineStyle != 0 {
            c.setLineDash(phase: state.dashOffset, lengths: state.dashes)
        }
        c.setStrokeColor(x11Color(state.foreground))
        c.addPath(path)
        c.strokePath()
    }

    /// Fill a path with the GC foreground (fill styles are applied by renderOp)
    func fillX11Path(_ c: CGContext, _ path: CGPath, rule: CGPathFillRule) {
        c.setFillColor(x11Color(gc.foreground))
        c.addPath(path)
        c.fillPath(using: rule)
    }

    /// Stroke or fill a path on a drawable with the current GC
    func drawPath(isWindow: Int32, drawableId: Int32, path: CGPath, fill: Bool, rule: CGPathFillRule) -> Int32 {
        guard let ctx = drawableContext(isWindow, drawableId) else {
            return BackendResult.error.rawValue
        }
        renderOp(ctx, bounds: path.boundingBoxOfPath, usesFillStyle: true) { c in
            if fill {
                self.fillX11Path(c, path, rule: rule)
            } else {
                self.strokeX11Path(c, path)
            }
        }
        finishDraw(isWindow, drawableId)
        return BackendResult.success.rawValue
    }

    /// Build an NSCursor from bitmap cursor bits and 0xRRGGBB colours
    func buildBitmapCursor(_ bc: X11BitmapCursor, foreground: UInt32, background: UInt32) -> NSCursor? {
        let count = bc.width * bc.height
        guard count > 0, bc.source.count == count, bc.mask.count == count else { return nil }
        // RGBA, premultiplied; masked-out pixels stay fully transparent
        var bytes = [UInt8](repeating: 0, count: count * 4)
        for i in 0..<count where bc.mask[i] {
            let color = bc.source[i] ? foreground : background
            bytes[i * 4] = UInt8((color >> 16) & 0xff)
            bytes[i * 4 + 1] = UInt8((color >> 8) & 0xff)
            bytes[i * 4 + 2] = UInt8(color & 0xff)
            bytes[i * 4 + 3] = 0xff
        }
        guard let provider = CGDataProvider(data: Data(bytes) as CFData),
              let image = CGImage(width: bc.width,
                                  height: bc.height,
                                  bitsPerComponent: 8,
                                  bitsPerPixel: 32,
                                  bytesPerRow: bc.width * 4,
                                  space: x11DeviceRGB,
                                  bitmapInfo: CGBitmapInfo(rawValue: x11BufferBitmapInfo),
                                  provider: provider,
                                  decode: nil,
                                  shouldInterpolate: false,
                                  intent: .defaultIntent) else {
            return nil
        }
        let nsImage = NSImage(cgImage: image, size: NSSize(width: bc.width, height: bc.height))
        // NSCursor hot spots use the image's top-left origin, like X11
        return NSCursor(image: nsImage, hotSpot: NSPoint(x: bc.xHot, y: bc.yHot))
    }
}

// MARK: - Drawing operations (C API)

@_cdecl("macos_backend_set_gc")
public func macos_backend_set_gc(_ handle: BackendHandle,
                                 values: UnsafePointer<Int32>, valueCount: Int32,
                                 clipRects: UnsafePointer<Int32>?, clipRectCount: Int32,
                                 dashes: UnsafePointer<UInt8>?, dashCount: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    guard Int(valueCount) >= kX11GCValueCount else { return BackendResult.error.rawValue }

    var state = X11GCState()
    state.function = values[0]
    state.planeMask = UInt32(bitPattern: values[1])
    state.foreground = UInt32(bitPattern: values[2])
    state.background = UInt32(bitPattern: values[3])
    state.lineWidth = values[4]
    state.lineStyle = values[5]
    state.capStyle = values[6]
    state.joinStyle = values[7]
    state.fillStyle = values[8]
    state.fillRule = values[9]
    state.arcMode = values[10]
    state.tile = Int(values[11])
    state.stipple = Int(values[12])
    state.tsX = Int(values[13])
    state.tsY = Int(values[14])
    state.clipX = Int(values[15])
    state.clipY = Int(values[16])
    state.clipMask = Int(values[17])
    if values[18] != 0 {
        var rects: [CGRect] = []
        if let cr = clipRects, clipRectCount > 0 {
            for i in 0..<Int(clipRectCount) {
                rects.append(CGRect(x: CGFloat(cr[i * 4]), y: CGFloat(cr[i * 4 + 1]),
                                    width: CGFloat(cr[i * 4 + 2]), height: CGFloat(cr[i * 4 + 3])))
            }
        }
        state.clipRects = rects
    }
    state.dashOffset = CGFloat(values[19])
    var dashList: [CGFloat] = []
    if let dp = dashes, dashCount > 0 {
        for i in 0..<Int(dashCount) where dp[i] > 0 {
            dashList.append(CGFloat(dp[i]))
        }
    }
    state.dashes = dashList.isEmpty ? [4, 4] : dashList

    backend.gc = state
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_clear_area")
public func macos_backend_clear_area(_ handle: BackendHandle, windowId: Int32,
                                    x: Int32, y: Int32, width: Int32, height: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    guard let context = backend.getWindowContext(id: Int(windowId)) else { return BackendResult.error.rawValue }

    let rect = CGRect(x: CGFloat(x), y: CGFloat(y), width: CGFloat(width), height: CGFloat(height))
    context.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
    context.fill(rect)

    backend.releaseWindowContext(id: Int(windowId))
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_draw_rectangle")
public func macos_backend_draw_rectangle(_ handle: BackendHandle, isWindow: Int32, drawableId: Int32,
                                        x: Int32, y: Int32, width: Int32, height: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    let rect = CGRect(x: CGFloat(x), y: CGFloat(y), width: CGFloat(width), height: CGFloat(height))
    let path = CGPath(rect: rect, transform: nil)
    return backend.drawPath(isWindow: isWindow, drawableId: drawableId, path: path, fill: false, rule: .winding)
}

@_cdecl("macos_backend_fill_rectangle")
public func macos_backend_fill_rectangle(_ handle: BackendHandle, isWindow: Int32, drawableId: Int32,
                                        x: Int32, y: Int32, width: Int32, height: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    let rect = CGRect(x: CGFloat(x), y: CGFloat(y), width: CGFloat(width), height: CGFloat(height))
    let path = CGPath(rect: rect, transform: nil)
    return backend.drawPath(isWindow: isWindow, drawableId: drawableId, path: path, fill: true, rule: .winding)
}

/// Draw a polyline (`segments == 0`, points joined in order) or independent
/// segments (`segments != 0`, consecutive point pairs). `points` holds
/// `pointCount` (x, y) pairs.
@_cdecl("macos_backend_draw_lines")
public func macos_backend_draw_lines(_ handle: BackendHandle, isWindow: Int32, drawableId: Int32,
                                     points: UnsafePointer<Int32>, pointCount: Int32,
                                     segments: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    let n = Int(pointCount)
    if n < 2 {
        return BackendResult.success.rawValue
    }
    func pt(_ i: Int) -> CGPoint {
        return CGPoint(x: CGFloat(points[i * 2]), y: CGFloat(points[i * 2 + 1]))
    }
    let path = CGMutablePath()
    if segments != 0 {
        var i = 0
        while i + 1 < n {
            path.move(to: pt(i))
            path.addLine(to: pt(i + 1))
            i += 2
        }
    } else {
        path.move(to: pt(0))
        // A polyline whose last point equals its first is closed (joined)
        let closed = n > 2 && pt(0) == pt(n - 1)
        let last = closed ? n - 1 : n
        for i in 1..<last {
            path.addLine(to: pt(i))
        }
        if closed {
            path.closeSubpath()
        }
    }
    return backend.drawPath(isWindow: isWindow, drawableId: drawableId, path: path, fill: false, rule: .winding)
}

/// Draw single pixels in the foreground colour (fill style does not apply)
@_cdecl("macos_backend_draw_points")
public func macos_backend_draw_points(_ handle: BackendHandle, isWindow: Int32, drawableId: Int32,
                                      points: UnsafePointer<Int32>, pointCount: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    let n = Int(pointCount)
    if n < 1 {
        return BackendResult.success.rawValue
    }
    guard let ctx = backend.drawableContext(isWindow, drawableId) else {
        return BackendResult.error.rawValue
    }
    let path = CGMutablePath()
    for i in 0..<n {
        path.addRect(CGRect(x: CGFloat(points[i * 2]), y: CGFloat(points[i * 2 + 1]), width: 1, height: 1))
    }
    backend.renderOp(ctx, bounds: path.boundingBoxOfPath, usesFillStyle: false) { c in
        c.setFillColor(x11Color(backend.gc.foreground))
        c.addPath(path)
        c.fillPath(using: .winding)
    }
    backend.finishDraw(isWindow, drawableId)
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_draw_arc")
public func macos_backend_draw_arc(_ handle: BackendHandle, isWindow: Int32, drawableId: Int32,
                                   x: Int32, y: Int32, width: Int32, height: Int32,
                                   angle1: Int32, angle2: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    let path = x11ArcPath(x: x, y: y, width: width, height: height,
                          angle1: angle1, angle2: angle2, filled: false, arcMode: backend.gc.arcMode)
    return backend.drawPath(isWindow: isWindow, drawableId: drawableId, path: path, fill: false, rule: .winding)
}

@_cdecl("macos_backend_fill_arc")
public func macos_backend_fill_arc(_ handle: BackendHandle, isWindow: Int32, drawableId: Int32,
                                   x: Int32, y: Int32, width: Int32, height: Int32,
                                   angle1: Int32, angle2: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    let path = x11ArcPath(x: x, y: y, width: width, height: height,
                          angle1: angle1, angle2: angle2, filled: true, arcMode: backend.gc.arcMode)
    return backend.drawPath(isWindow: isWindow, drawableId: drawableId, path: path, fill: true, rule: .winding)
}

@_cdecl("macos_backend_fill_polygon")
public func macos_backend_fill_polygon(_ handle: BackendHandle, isWindow: Int32, drawableId: Int32,
                                       points: UnsafePointer<Int32>, pointCount: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    let n = Int(pointCount)
    if n < 3 {
        return BackendResult.success.rawValue
    }
    let path = CGMutablePath()
    path.move(to: CGPoint(x: CGFloat(points[0]), y: CGFloat(points[1])))
    for i in 1..<n {
        path.addLine(to: CGPoint(x: CGFloat(points[i * 2]), y: CGFloat(points[i * 2 + 1])))
    }
    path.closeSubpath()
    let rule: CGPathFillRule = backend.gc.fillRule == 1 ? .winding : .evenOdd
    return backend.drawPath(isWindow: isWindow, drawableId: drawableId, path: path, fill: true, rule: rule)
}

/// Put an image. `data` is 32bpp little-endian BGRX, row 0 at the top,
/// `width * 4` bytes per row (the Rust side converts every X11 format).
@_cdecl("macos_backend_put_image")
public func macos_backend_put_image(_ handle: BackendHandle, isWindow: Int32, drawableId: Int32,
                                    width: Int32, height: Int32, dstX: Int32, dstY: Int32,
                                    data: UnsafePointer<UInt8>, dataLength: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    let w = Int(width)
    let h = Int(height)
    if w <= 0 || h <= 0 {
        return BackendResult.success.rawValue
    }
    guard Int(dataLength) >= w * h * 4 else {
        NSLog("put_image: data too short (\(dataLength) < \(w * h * 4))")
        return BackendResult.error.rawValue
    }
    guard let ctx = backend.drawableContext(isWindow, drawableId) else {
        return BackendResult.error.rawValue
    }
    guard let image = x11ImageFromBGRX(Data(bytes: data, count: w * h * 4), width: w, height: h) else {
        backend.finishDraw(isWindow, drawableId)
        return BackendResult.error.rawValue
    }
    let bounds = CGRect(x: CGFloat(dstX), y: CGFloat(dstY), width: CGFloat(w), height: CGFloat(h))
    backend.renderOp(ctx, bounds: bounds, usesFillStyle: false) { c in
        x11DrawImage(c, image, x: Int(dstX), y: Int(dstY))
    }
    backend.finishDraw(isWindow, drawableId)
    return BackendResult.success.rawValue
}

/// Read pixels into `buffer` as 32bpp little-endian BGRA (alpha 0xff), row 0 at the top
@_cdecl("macos_backend_get_image")
public func macos_backend_get_image(_ handle: BackendHandle, isWindow: Int32, drawableId: Int32,
                                    x: Int32, y: Int32, width: Int32, height: Int32,
                                    buffer: UnsafeMutablePointer<UInt8>, bufferSize: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    let w = Int(width)
    let h = Int(height)
    guard w >= 0, h >= 0, Int(bufferSize) >= w * h * 4 else { return BackendResult.error.rawValue }
    guard let ctx = backend.drawableContext(isWindow, drawableId) else { return BackendResult.error.rawValue }

    let pixels = x11ReadRegion(ctx, x: Int(x), y: Int(y), width: w, height: h)
    for i in 0..<(w * h) {
        let p = pixels[i]
        buffer[i * 4] = UInt8(p & 0xff)
        buffer[i * 4 + 1] = UInt8((p >> 8) & 0xff)
        buffer[i * 4 + 2] = UInt8((p >> 16) & 0xff)
        buffer[i * 4 + 3] = 0xff
    }
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_copy_area")
public func macos_backend_copy_area(_ handle: BackendHandle,
                                    srcIsWindow: Int32, srcDrawableId: Int32,
                                    dstIsWindow: Int32, dstDrawableId: Int32,
                                    srcX: Int32, srcY: Int32,
                                    width: Int32, height: Int32,
                                    dstX: Int32, dstY: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()

    guard let srcCtx = backend.drawableContext(srcIsWindow, srcDrawableId) else {
        NSLog("copy_area: ERROR - source context not found")
        return BackendResult.error.rawValue
    }
    guard let dstCtx = backend.drawableContext(dstIsWindow, dstDrawableId) else {
        NSLog("copy_area: ERROR - destination context not found")
        return BackendResult.error.rawValue
    }

    // Only the part of the source rectangle inside the source drawable is copied
    var sx = Int(srcX)
    var sy = Int(srcY)
    var dx = Int(dstX)
    var dy = Int(dstY)
    var w = Int(width)
    var h = Int(height)
    if sx < 0 {
        w += sx
        dx -= sx
        sx = 0
    }
    if sy < 0 {
        h += sy
        dy -= sy
        sy = 0
    }
    w = min(w, srcCtx.width - sx)
    h = min(h, srcCtx.height - sy)
    if w <= 0 || h <= 0 {
        return BackendResult.success.rawValue
    }

    // Snapshot the source first so overlapping copies within one drawable work
    let pixels = x11ReadRegion(srcCtx, x: sx, y: sy, width: w, height: h)
    guard let image = x11ImageFromPixels(pixels, width: w, height: h) else {
        return BackendResult.error.rawValue
    }
    let bounds = CGRect(x: CGFloat(dx), y: CGFloat(dy), width: CGFloat(w), height: CGFloat(h))
    backend.renderOp(dstCtx, bounds: bounds, usesFillStyle: false) { c in
        x11DrawImage(c, image, x: dx, y: dy)
    }
    backend.finishDraw(dstIsWindow, dstDrawableId)
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_flush")
public func macos_backend_flush(_ handle: BackendHandle) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()

    // Use a semaphore to wait for the async work to complete
    // This ensures display updates happen before returning, without deadlocking
    let semaphore = DispatchSemaphore(value: 0)

    DispatchQueue.main.async {
        // Update all content views
        for (id, contentView) in backend.windowContentViews {
            if let buffer = backend.windowBuffers[id], let window = backend.windows[id] {
                guard buffer.context != nil else {
                    continue
                }
                contentView.updateContents()
                window.display()
            }
        }

        semaphore.signal()
    }

    // Wait with a timeout to avoid deadlock if main thread is blocked
    _ = semaphore.wait(timeout: .now() + 0.5)

    return BackendResult.success.rawValue
}

// MARK: - Text

/// Installed font family names keyed by their lowercased form (X11 font
/// names are case-insensitive)
let x11FontFamilies: [String: String] = {
    var map: [String: String] = [:]
    if let names = CTFontManagerCopyAvailableFontFamilyNames() as? [String] {
        for name in names {
            map[name.lowercased()] = name
        }
    }
    return map
}()

/// A font of the installed `family` (exact family name) at `size` points,
/// with the bold/italic traits when the family has them; nil if Core Text
/// substitutes another family
func x11FontInFamily(_ family: String, size: CGFloat, bold: Bool, italic: Bool) -> CTFont? {
    let attributes: [String: Any] = [kCTFontFamilyNameAttribute as String: family]
    let descriptor = CTFontDescriptorCreateWithAttributes(attributes as CFDictionary)
    let plain = CTFontCreateWithFontDescriptor(descriptor, size, nil)
    let realized = CTFontCopyFamilyName(plain) as String
    if realized.caseInsensitiveCompare(family) != .orderedSame {
        return nil
    }
    let boldTrait = CTFontSymbolicTraits(rawValue: 1 << 1)   // kCTFontTraitBold
    let italicTrait = CTFontSymbolicTraits(rawValue: 1 << 0) // kCTFontTraitItalic
    var wanted = CTFontSymbolicTraits(rawValue: 0)
    if bold {
        wanted.insert(boldTrait)
    }
    if italic {
        wanted.insert(italicTrait)
    }
    if wanted.rawValue == 0 {
        return plain
    }
    if let styled = CTFontCreateCopyWithSymbolicTraits(plain, size, nil, wanted, wanted) {
        return styled
    }
    // The family may have only one of the two (e.g. bold but no italic)
    if bold, let styled = CTFontCreateCopyWithSymbolicTraits(plain, size, nil, boldTrait, boldTrait) {
        return styled
    }
    if italic, let styled = CTFontCreateCopyWithSymbolicTraits(plain, size, nil, italicTrait, italicTrait) {
        return styled
    }
    return plain
}

/// Core Text font for an X11 font request (see src/backend/xlfd.rs):
/// `family` if installed (empty = none), else a face of the `generic` class
/// (0 monospace, 1 sans-serif, 2 serif). Scaled so that ascent + descent
/// equals `pixelSize`, like the cell height of X bitmap fonts, and, when
/// `charWidth` > 0 (the cell width of a character cell font), scaled
/// horizontally (font matrix) so that "0" advances `charWidth` pixels.
func x11CreateFont(family: String, generic: Int32, weight: Int32, italic: Bool, pixelSize: Int32,
                   charWidth: Int32 = 0) -> CTFont {
    var candidates: [String] = []
    if !family.isEmpty {
        candidates.append(family)
    }
    switch generic {
    case 1:
        candidates += ["Helvetica", "Arial", "Helvetica Neue"]
    case 2:
        candidates += ["Times New Roman", "Times", "Georgia"]
    default:
        candidates += ["Menlo", "Monaco", "Courier New", "Courier"]
    }
    let size = CGFloat(max(pixelSize, 1))
    var found: CTFont? = nil
    for candidate in candidates {
        if let name = x11FontFamilies[candidate.lowercased()],
           let font = x11FontInFamily(name, size: size, bold: weight >= 600, italic: italic) {
            found = font
            break
        }
    }
    var font = found ?? CTFontCreateWithName("Menlo" as CFString, size, nil)
    let height = CTFontGetAscent(font) + CTFontGetDescent(font)
    if height > 0 {
        let scaled = size * size / height
        if abs(scaled - size) > 0.01 {
            font = CTFontCreateCopyWithAttributes(font, scaled, nil, nil)
        }
    }
    if charWidth > 0 {
        let natural = x11FontAdvanceOfZero(font)
        if natural > 0 {
            let factor = CGFloat(charWidth) / natural
            if abs(factor - 1) > 0.001 {
                var matrix = CGAffineTransform(scaleX: factor, y: 1)
                font = CTFontCreateCopyWithAttributes(font, CTFontGetSize(font), &matrix, nil)
            }
        }
    }
    return font
}

/// Advance of "0" in `font` (0 if it has none)
func x11FontAdvanceOfZero(_ font: CTFont) -> CGFloat {
    var chars: [UniChar] = [0x30] // "0"
    var glyphs: [CGGlyph] = [0]
    if CTFontGetGlyphsForCharacters(font, &chars, &glyphs, 1) {
        return CTFontGetAdvancesForGlyphs(font, .horizontal, &glyphs, nil, 1)
    }
    return 0
}

/// Cache key of a font: PostScript name, size and horizontal scale (fonts
/// of character cell requests are scaled by their matrix)
func x11FontKey(_ font: CTFont) -> String {
    return "\(CTFontCopyPostScriptName(font) as String)@\(CTFontGetSize(font))x\(CTFontGetMatrix(font).a)"
}

/// Integer ascent and descent of a font, as reported to X clients and used
/// for the ImageText background box
func x11FontAscentDescent(_ font: CTFont) -> (Int32, Int32) {
    let ascent = Int32(CTFontGetAscent(font).rounded())
    let total = Int32((CTFontGetAscent(font) + CTFontGetDescent(font)).rounded())
    return (max(ascent, 0), max(total - ascent, 0))
}

/// Advance of "0" in pixels (the per-character width reported to X clients)
func x11FontCharWidth(_ font: CTFont) -> Int32 {
    let advance = x11FontAdvanceOfZero(font)
    if advance > 0 {
        return Int32(max(advance.rounded(), 1))
    }
    return Int32(max((CTFontGetSize(font) * 0.6).rounded(), 1))
}

func x11IsHighSurrogate(_ unit: UniChar) -> Bool {
    return unit >= 0xD800 && unit <= 0xDBFF
}

func x11IsLowSurrogate(_ unit: UniChar) -> Bool {
    return unit >= 0xDC00 && unit <= 0xDFFF
}

/// Whether `font` is Apple's LastResort font, whose placeholder glyphs
/// cover every code point: it never counts as having a character
func x11IsLastResort(_ font: CTFont) -> Bool {
    return (CTFontCopyPostScriptName(font) as String) == "LastResort"
}

/// Fallback fonts for characters a font lacks: the system cascade list
/// for the user's preferred languages
/// (CTFontCopyDefaultCascadeListForLanguages), instantiated at the font's
/// size, cached per font name and size. Used by both drawing and metrics
/// so QueryFont matches what is drawn.
final class X11FontCascade {
    static let shared = X11FontCascade()

    private var cache: [String: [CTFont]] = [:]
    private let lock = NSLock()

    func fonts(for font: CTFont) -> [CTFont] {
        let size = CTFontGetSize(font)
        let key = x11FontKey(font)
        lock.lock()
        defer { lock.unlock() }
        if let cached = cache[key] {
            return cached
        }
        var fonts: [CTFont] = []
        let languages = CFLocaleCopyPreferredLanguages()
        if let list = CTFontCopyDefaultCascadeListForLanguages(font, languages) {
            for item in list as NSArray {
                let descriptor = item as! CTFontDescriptor
                let fallback = CTFontCreateWithFontDescriptor(descriptor, size, nil)
                if !x11IsLastResort(fallback) {
                    fonts.append(fallback)
                }
            }
        }
        cache[key] = fonts
        return fonts
    }
}

/// Fonts Core Text chose (CTFontCreateForString) for characters a font
/// and its cascade list lack, cached per base font (PostScript name and
/// size): the font found for each character (or that none has it), and
/// the fallback fonts found so far in each 128-character block, tried
/// before asking Core Text again. Measuring a font (all rows of
/// NATIVE_FONT_LAST_ROW) thus asks Core Text about once per fallback font
/// and block rather than once per character, and drawing, which goes
/// through the same cache, uses the fonts the metrics were computed with.
final class X11FallbackCache {
    static let shared = X11FallbackCache()

    final class Entry {
        /// Distinct fallback fonts found for the base font
        var fonts: [CTFont] = []
        /// PostScript name of each of `fonts`, for deduplication
        var names: [String: Int] = [:]
        /// Indices in `fonts` of the fonts found in each block
        var blocks: [UInt32: [Int]] = [:]
        /// Character (scalar value) -> index in `fonts`, -1: no font
        var chars: [UInt32: Int] = [:]

        /// Index of `font` in `fonts`, adding it if new
        func add(_ font: CTFont) -> Int {
            let name = CTFontCopyPostScriptName(font) as String
            if let index = names[name] {
                return index
            }
            fonts.append(font)
            names[name] = fonts.count - 1
            return fonts.count - 1
        }
    }

    private var entries: [String: Entry] = [:]
    let lock = NSLock()

    /// The cache entry of base font `font` (call with `lock` held)
    func entry(for font: CTFont) -> Entry {
        let key = x11FontKey(font)
        if let entry = entries[key] {
            return entry
        }
        let entry = Entry()
        entries[key] = entry
        return entry
    }
}

/// Glyph of the character made of `chars` (one unit, or a surrogate
/// pair) in `font`, 0 if it has none
func x11GlyphOf(_ font: CTFont, _ chars: [UniChar]) -> CGGlyph {
    var found = [CGGlyph](repeating: 0, count: chars.count)
    if !CTFontGetGlyphsForCharacters(font, chars, &found, chars.count) {
        return 0
    }
    return found[0]
}

/// Scalar value of the character made of `chars` (one unit, or a
/// surrogate pair)
func x11ScalarOf(_ chars: [UniChar]) -> UInt32 {
    if chars.count == 2 {
        return 0x10000 + ((UInt32(chars[0]) - 0xD800) << 10) + (UInt32(chars[1]) - 0xDC00)
    }
    return UInt32(chars[0])
}

/// Whether Core Text should be asked (CTFontCreateForString) for a font
/// for `unit` once the cascade list has none: not for control
/// characters, unassigned code points or lone surrogates, which no font
/// draws (this keeps measuring whole rows of the BMP cheap)
func x11WorthSearching(_ unit: UniChar) -> Bool {
    guard let scalar = Unicode.Scalar(unit) else {
        return false
    }
    switch scalar.properties.generalCategory {
    case .control, .unassigned, .surrogate, .privateUse:
        return false
    default:
        return true
    }
}

/// The font and glyph that draw each UTF-16 unit of `units`: `font`'s
/// glyph when it has one, else that of the first fallback font having the
/// character (cascade list, then CTFontCreateForString through
/// X11FallbackCache). Units no font
/// has get a nil font and glyph 0, as does the low half of a surrogate
/// pair (CTFontGetGlyphsForCharacters convention).
func x11ResolveGlyphs(_ font: CTFont, _ units: [UniChar]) -> ([CTFont?], [CGGlyph]) {
    let n = units.count
    var glyphs = [CGGlyph](repeating: 0, count: n)
    var fonts = [CTFont?](repeating: font, count: n)
    if n == 0 {
        return (fonts, glyphs)
    }
    _ = CTFontGetGlyphsForCharacters(font, units, &glyphs, n)
    // The units of the character starting at unit i (1, or 2 for a pair)
    func charUnits(_ i: Int) -> [UniChar] {
        if x11IsHighSurrogate(units[i]) && i + 1 < n && x11IsLowSurrogate(units[i + 1]) {
            return [units[i], units[i + 1]]
        }
        return [units[i]]
    }
    var missing: [Int] = []
    for i in 0..<n where glyphs[i] == 0 && !x11IsLowSurrogate(units[i]) {
        missing.append(i)
        fonts[i] = nil
    }
    if missing.isEmpty {
        return (fonts, glyphs)
    }
    for fallback in X11FontCascade.shared.fonts(for: font) {
        if missing.isEmpty {
            break
        }
        var chars: [UniChar] = []
        var starts: [Int] = []
        for i in missing {
            starts.append(chars.count)
            chars.append(contentsOf: charUnits(i))
        }
        var found = [CGGlyph](repeating: 0, count: chars.count)
        _ = CTFontGetGlyphsForCharacters(fallback, chars, &found, chars.count)
        var still: [Int] = []
        for (k, i) in missing.enumerated() {
            let glyph = found[starts[k]]
            if glyph != 0 {
                glyphs[i] = glyph
                fonts[i] = fallback
            } else {
                still.append(i)
            }
        }
        missing = still
    }
    if missing.isEmpty {
        return (fonts, glyphs)
    }
    // Then the fonts Core Text picks (CTFontCreateForString), through the
    // per-base-font cache: a character is looked up in the fonts already
    // found for its block first; Core Text is asked only when none has it,
    // for the run of consecutive missing characters starting there (it
    // returns a font for the run's first character, often covering the
    // rest of the run, which then hits the block's fonts)
    let cache = X11FallbackCache.shared
    cache.lock.lock()
    defer { cache.lock.unlock() }
    let entry = cache.entry(for: font)
    for (k, i) in missing.enumerated() {
        let chars = charUnits(i)
        if chars.count == 1 && !x11WorthSearching(chars[0]) {
            continue
        }
        let scalar = x11ScalarOf(chars)
        if let known = entry.chars[scalar] {
            if known >= 0 {
                let glyph = x11GlyphOf(entry.fonts[known], chars)
                if glyph != 0 {
                    glyphs[i] = glyph
                    fonts[i] = entry.fonts[known]
                }
            }
            continue
        }
        let block = scalar >> 7
        var resolved = -1
        for index in entry.blocks[block] ?? [] {
            let glyph = x11GlyphOf(entry.fonts[index], chars)
            if glyph != 0 {
                glyphs[i] = glyph
                fonts[i] = entry.fonts[index]
                resolved = index
                break
            }
        }
        if resolved < 0 {
            // The run of consecutive missing characters of this block
            // starting at unit i (at most 64 units)
            var run = chars
            var next = i + chars.count
            for j in missing[(k + 1)...] {
                let more = charUnits(j)
                if j != next || run.count + more.count > 64 || x11ScalarOf(more) >> 7 != block {
                    break
                }
                run += more
                next = j + more.count
            }
            let string = String(utf16CodeUnits: run, count: run.count) as CFString
            let candidate = CTFontCreateForString(font, string, CFRange(location: 0, length: run.count))
            if !x11IsLastResort(candidate) {
                let glyph = x11GlyphOf(candidate, chars)
                if glyph != 0 {
                    let index = entry.add(candidate)
                    if !(entry.blocks[block] ?? []).contains(index) {
                        entry.blocks[block, default: []].append(index)
                    }
                    glyphs[i] = glyph
                    fonts[i] = entry.fonts[index]
                    resolved = index
                }
            }
        }
        entry.chars[scalar] = resolved
    }
    return (fonts, glyphs)
}

/// Indices of `fonts` grouped by font (nil entries left out). Fonts are
/// grouped by identity (x11ResolveGlyphs hands out the same font objects
/// for the same font), which keeps this linear for whole rows of the BMP.
func x11GroupByFont(_ fonts: [CTFont?]) -> [(CTFont, [Int])] {
    var groups: [(CTFont, [Int])] = []
    var groupOf: [ObjectIdentifier: Int] = [:]
    for (i, font) in fonts.enumerated() {
        guard let font = font else {
            continue
        }
        let id = ObjectIdentifier(font)
        if let g = groupOf[id] {
            groups[g].1.append(i)
        } else {
            groupOf[id] = groups.count
            groups.append((font, [i]))
        }
    }
    return groups
}

extension MacOSBackendImpl {
    /// Font for text drawn with X11 font `fontId` (0 or unknown = `fixed`)
    func textFont(_ fontId: UInt32) -> CTFont {
        if fontId != 0, let font = fonts[fontId] {
            return font
        }
        if let font = defaultFont {
            return font
        }
        // `fixed`: 6x13 cells
        let font = x11CreateFont(family: "", generic: 0, weight: 400, italic: false, pixelSize: 13,
                                 charWidth: 6)
        defaultFont = font
        return font
    }
}

@_cdecl("macos_backend_open_font")
public func macos_backend_open_font(_ handle: BackendHandle, fontId: UInt32,
                                    family: UnsafePointer<CChar>, generic: Int32,
                                    weight: Int32, italic: Int32, pixelSize: Int32,
                                    charWidth: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    backend.fonts[fontId] = x11CreateFont(family: String(cString: family), generic: generic,
                                          weight: weight, italic: italic != 0, pixelSize: pixelSize,
                                          charWidth: charWidth)
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_close_font")
public func macos_backend_close_font(_ handle: BackendHandle, fontId: UInt32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    backend.fonts.removeValue(forKey: fontId)
    return BackendResult.success.rawValue
}

/// Per-character X11 metrics of the font the arguments would open, for
/// the `count` characters from U+`first`: five integers per character in
/// `out` (left bearing, right bearing, advance, ascent, descent; ink box
/// rounded outwards, advance rounded as x11TextGlyphs draws it).
/// Characters the font lacks are measured in the fallback font that draws
/// them (x11ResolveGlyphs); characters no font has are all-zero
/// (nonexistent in X11 terms, drawn as the default character, the space).
@_cdecl("macos_backend_font_char_metrics")
public func macos_backend_font_char_metrics(_ handle: BackendHandle,
                                            family: UnsafePointer<CChar>, generic: Int32,
                                            weight: Int32, italic: Int32, pixelSize: Int32,
                                            charWidth: Int32,
                                            first: UInt32, count: Int32,
                                            out: UnsafeMutablePointer<Int32>) -> Int32 {
    let font = x11CreateFont(family: String(cString: family), generic: generic,
                             weight: weight, italic: italic != 0, pixelSize: pixelSize,
                             charWidth: charWidth)
    let n = Int(max(count, 0))
    if n == 0 {
        return BackendResult.success.rawValue
    }
    var chars = [UniChar](repeating: 0, count: n)
    for i in 0..<n {
        chars[i] = UniChar(truncatingIfNeeded: first &+ UInt32(i))
    }
    for i in 0..<(n * 5) {
        out[i] = 0
    }
    // Lone surrogate code units are not characters: measure them as missing
    for i in 0..<n where x11IsHighSurrogate(chars[i]) || x11IsLowSurrogate(chars[i]) {
        chars[i] = 0
    }
    let (fonts, glyphs) = x11ResolveGlyphs(font, chars)
    for (groupFont, indices) in x11GroupByFont(fonts) {
        let groupGlyphs = indices.map { glyphs[$0] }
        let m = groupGlyphs.count
        var advances = [CGSize](repeating: .zero, count: m)
        _ = CTFontGetAdvancesForGlyphs(groupFont, .horizontal, groupGlyphs, &advances, m)
        var rects = [CGRect](repeating: .zero, count: m)
        _ = CTFontGetBoundingRectsForGlyphs(groupFont, .horizontal, groupGlyphs, &rects, m)
        for (k, i) in indices.enumerated() {
            let r = rects[k]
            var lsb: Int32 = 0
            var rsb: Int32 = 0
            var ascent: Int32 = 0
            var descent: Int32 = 0
            if !r.isNull && r.width > 0 && r.height > 0 {
                lsb = Int32(r.minX.rounded(.down))
                rsb = Int32(r.maxX.rounded(.up))
                ascent = Int32(r.maxY.rounded(.up))
                descent = Int32((-r.minY).rounded(.up))
            }
            out[i * 5] = lsb
            out[i * 5 + 1] = rsb
            out[i * 5 + 2] = Int32(advances[k].width.rounded())
            out[i * 5 + 3] = ascent
            out[i * 5 + 4] = descent
        }
    }
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_font_metrics")
public func macos_backend_font_metrics(_ handle: BackendHandle,
                                       family: UnsafePointer<CChar>, generic: Int32,
                                       weight: Int32, italic: Int32, pixelSize: Int32,
                                       charWidth: Int32,
                                       ascent: UnsafeMutablePointer<Int32>,
                                       descent: UnsafeMutablePointer<Int32>,
                                       advance: UnsafeMutablePointer<Int32>) -> Int32 {
    let font = x11CreateFont(family: String(cString: family), generic: generic,
                             weight: weight, italic: italic != 0, pixelSize: pixelSize,
                             charWidth: charWidth)
    let (a, d) = x11FontAscentDescent(font)
    ascent.pointee = a
    descent.pointee = d
    advance.pointee = x11FontCharWidth(font)
    return BackendResult.success.rawValue
}

/// Fonts and glyphs drawing `text` with `font` and their X11 advances
/// (rounded to whole pixels, as reported per character by
/// macos_backend_font_char_metrics). Characters the font lacks use the
/// fallback font that has them (x11ResolveGlyphs); characters no font has
/// draw as the space (the X default character the metrics declare); the
/// low half of a surrogate pair adds nothing.
func x11TextGlyphs(_ font: CTFont, _ text: String) -> ([CTFont], [CGGlyph], [CGFloat]) {
    let units = Array(text.utf16)
    if units.isEmpty {
        return ([], [], [])
    }
    let (fonts, glyphs) = x11ResolveGlyphs(font, units)
    var space: [UniChar] = [0x20]
    var spaceGlyph: [CGGlyph] = [0]
    _ = CTFontGetGlyphsForCharacters(font, &space, &spaceGlyph, 1)
    var outFonts: [CTFont] = []
    var outGlyphs: [CGGlyph] = []
    var advances: [CGFloat] = []
    for (i, unit) in units.enumerated() where !x11IsLowSurrogate(unit) {
        let glyphFont = fonts[i] ?? font
        let glyph = fonts[i] == nil ? spaceGlyph[0] : glyphs[i]
        var g = [glyph]
        var advance = CGSize.zero
        _ = CTFontGetAdvancesForGlyphs(glyphFont, .horizontal, &g, &advance, 1)
        outFonts.append(glyphFont)
        outGlyphs.append(glyph)
        advances.append(advance.width.rounded())
    }
    return (outFonts, outGlyphs, advances)
}

/// Draw text with X11 text semantics, baseline origin at (x, y), glyphs
/// aliased (like X bitmap fonts) at whole-pixel advances.
/// `image` != 0 (ImageText): first fill the box from the baseline up by the
/// font ascent, down by its descent and as wide as the text advance with
/// the GC background; the fill style is ignored. `image` == 0 (PolyText):
/// only the glyphs, through the GC fill style. Both go through the GC
/// function, plane mask and clip in one pass.
@_cdecl("macos_backend_draw_text")
public func macos_backend_draw_text(_ handle: BackendHandle, isWindow: Int32, drawableId: Int32,
                                    x: Int32, y: Int32,
                                    text: UnsafePointer<CChar>, fontId: UInt32,
                                    image: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    let textStr = String(cString: text)

    guard let ctx = backend.drawableContext(isWindow, drawableId) else {
        NSLog("draw_text: ERROR - no context!")
        return BackendResult.error.rawValue
    }

    let font = backend.textFont(fontId)
    let (glyphFonts, glyphs, advances) = x11TextGlyphs(font, textStr)
    var positions: [CGPoint] = []
    var pen: CGFloat = 0
    for advance in advances {
        positions.append(CGPoint(x: pen, y: 0))
        pen += advance
    }
    let textWidth = pen
    let (fontAscent, fontDescent) = x11FontAscentDescent(font)
    let box = CGRect(x: CGFloat(x), y: CGFloat(y - fontAscent),
                     width: textWidth, height: CGFloat(fontAscent + fontDescent))
    // Runs of consecutive glyphs drawn with the same (primary or
    // fallback) font
    var fontRuns: [(CTFont, Range<Int>)] = []
    for (i, glyphFont) in glyphFonts.enumerated() {
        if let last = fontRuns.last, CFEqual(last.0, glyphFont) {
            fontRuns[fontRuns.count - 1].1 = last.1.lowerBound..<(i + 1)
        } else {
            fontRuns.append((glyphFont, i..<(i + 1)))
        }
    }
    let runs = fontRuns
    // Ink can reach past the cell box (bearings, tall glyphs, fallback
    // fonts with larger extents)
    let ink = runs.reduce(CTFontGetBoundingBox(font)) { $0.union(CTFontGetBoundingBox($1.0)) }
    let glyphBounds = CGRect(x: CGFloat(x) + min(ink.minX, 0), y: CGFloat(y) - ink.maxY,
                             width: textWidth + max(ink.width, 0), height: ink.height)
    let bounds = box.union(glyphBounds)
    let foreground = x11Color(backend.gc.foreground)
    let background = x11Color(backend.gc.background)
    let isImage = image != 0

    backend.renderOp(ctx, bounds: bounds, usesFillStyle: !isImage) { c in
        if isImage && box.width > 0 && box.height > 0 {
            c.setFillColor(background)
            c.fill(box)
        }
        if glyphs.isEmpty {
            return
        }
        // Core Text draws Y-up; flip locally around the baseline origin so
        // glyphs are upright in the X11 (Y-down) user space
        c.saveGState()
        c.setShouldAntialias(false)
        c.setShouldSmoothFonts(false)
        c.setFillColor(foreground)
        c.translateBy(x: CGFloat(x), y: CGFloat(y))
        c.scaleBy(x: 1.0, y: -1.0)
        c.textMatrix = .identity
        for (runFont, range) in runs {
            CTFontDrawGlyphs(runFont, Array(glyphs[range]), Array(positions[range]), range.count, c)
        }
        c.restoreGState()
    }

    backend.finishDraw(isWindow, drawableId)
    return BackendResult.success.rawValue
}

/// Save a window's backing buffer to a PNG file (for debugging/testing)
@_cdecl("macos_backend_save_window_to_png")
public func macos_backend_save_window_to_png(_ handle: BackendHandle, windowId: Int32, path: UnsafePointer<CChar>) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    let pathStr = String(cString: path)

    guard let buffer = backend.windowBuffers[Int(windowId)],
          let context = buffer.context,
          let cgImage = context.makeImage() else {
        return BackendResult.error.rawValue
    }

    let url = URL(fileURLWithPath: pathStr)
    guard let destination = CGImageDestinationCreateWithURL(url as CFURL, "public.png" as CFString, 1, nil) else {
        return BackendResult.error.rawValue
    }

    CGImageDestinationAddImage(destination, cgImage, nil)
    if CGImageDestinationFinalize(destination) {
        return BackendResult.success.rawValue
    }
    return BackendResult.error.rawValue
}

@_cdecl("macos_backend_poll_event")
public func macos_backend_poll_event(
    _ handle: BackendHandle,
    eventType: UnsafeMutablePointer<Int32>,
    windowId: UnsafeMutablePointer<Int32>,
    x: UnsafeMutablePointer<Int32>,
    y: UnsafeMutablePointer<Int32>,
    width: UnsafeMutablePointer<Int32>,
    height: UnsafeMutablePointer<Int32>,
    keycode: UnsafeMutablePointer<Int32>,
    button: UnsafeMutablePointer<Int32>,
    state: UnsafeMutablePointer<Int32>,
    time: UnsafeMutablePointer<Int32>
) -> Int32 {
    // Read from the event queue that NSView handlers write to
    // This works because NSApplication.run() dispatches events to views,
    // which then queue them for us to read here
    if let event = X11EventQueue.shared.dequeue() {
        NSLog("poll_event: dequeued event type=\(event.type), window=\(event.windowId), x=\(event.x), y=\(event.y), keycode=\(event.keycode)")
        eventType.pointee = event.type
        windowId.pointee = event.windowId
        x.pointee = event.x
        y.pointee = event.y
        width.pointee = event.width
        height.pointee = event.height
        keycode.pointee = event.keycode
        button.pointee = event.button
        state.pointee = event.state
        time.pointee = event.time
        return 1 // Has event
    }
    return 0 // No event
}

@_cdecl("macos_backend_wait_for_event")
public func macos_backend_wait_for_event(
    _ handle: BackendHandle,
    eventType: UnsafeMutablePointer<Int32>,
    windowId: UnsafeMutablePointer<Int32>,
    x: UnsafeMutablePointer<Int32>,
    y: UnsafeMutablePointer<Int32>,
    width: UnsafeMutablePointer<Int32>,
    height: UnsafeMutablePointer<Int32>,
    keycode: UnsafeMutablePointer<Int32>,
    button: UnsafeMutablePointer<Int32>,
    state: UnsafeMutablePointer<Int32>,
    time: UnsafeMutablePointer<Int32>
) -> Int32 {
    // Wait for an event by polling the queue with small sleeps
    // This is a blocking call that waits until an event is available
    while true {
        if let event = X11EventQueue.shared.dequeue() {
            NSLog("wait_for_event: dequeued event type=\(event.type), window=\(event.windowId)")
            eventType.pointee = event.type
            windowId.pointee = event.windowId
            x.pointee = event.x
            y.pointee = event.y
            width.pointee = event.width
            height.pointee = event.height
            keycode.pointee = event.keycode
            button.pointee = event.button
            state.pointee = event.state
            time.pointee = event.time
            return 1 // Has event
        }
        // Sleep briefly to avoid busy-waiting
        Thread.sleep(forTimeInterval: 0.01)
    }
}

// MARK: - Cursor Operations

/// Convert cursor type to NSCursor
func cursorTypeToNSCursor(_ cursorType: Int) -> NSCursor {
    switch cursorType {
    case 0: return NSCursor.arrow
    case 1: return NSCursor.iBeam
    case 2: return NSCursor.crosshair
    case 3: return NSCursor.pointingHand
    case 4: return NSCursor.closedHand
    case 5: return NSCursor.resizeLeftRight
    case 6: return NSCursor.resizeUpDown
    case 7: return NSCursor.operationNotAllowed
    case 8: return NSCursor.operationNotAllowed
    default: return NSCursor.arrow
    }
}

@_cdecl("macos_backend_create_cursor")
public func macos_backend_create_cursor(_ handle: BackendHandle, cursorType: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()

    let id = backend.nextId
    backend.nextId += 1

    let cursor = cursorTypeToNSCursor(Int(cursorType))
    backend.cursors[id] = cursor

    return Int32(id)
}

@_cdecl("macos_backend_free_cursor")
public func macos_backend_free_cursor(_ handle: BackendHandle, cursorId: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    backend.cursors.removeValue(forKey: Int(cursorId))
    backend.bitmapCursors.removeValue(forKey: Int(cursorId))
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_set_window_cursor")
public func macos_backend_set_window_cursor(_ handle: BackendHandle, windowId: Int32, cursorId: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()

    let cursor: NSCursor
    if cursorId == 0 {
        cursor = NSCursor.arrow
    } else if let c = backend.cursors[Int(cursorId)] {
        cursor = c
    } else {
        return BackendResult.error.rawValue
    }

    backend.windowCursors[Int(windowId)] = cursor

    // Set the cursor if the window is key
    DispatchQueue.main.async {
        if let window = backend.windows[Int(windowId)], window.isKeyWindow {
            cursor.set()
        }
    }

    return BackendResult.success.rawValue
}

/// Hide (visible == 0) or show the pointer (XFIXES HideCursor/ShowCursor).
/// NSCursor.hide()/unhide() calls must be balanced, so only state changes
/// are applied.
@_cdecl("macos_backend_set_cursor_visible")
public func macos_backend_set_cursor_visible(_ handle: BackendHandle, visible: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    let hide = visible == 0
    DispatchQueue.main.async {
        if hide != backend.cursorHidden {
            backend.cursorHidden = hide
            if hide {
                NSCursor.hide()
            } else {
                NSCursor.unhide()
            }
        }
    }
    return BackendResult.success.rawValue
}

/// Move the pointer to (x, y) in X11 root coordinates, which are global
/// display coordinates (origin at the top-left of the main display).
/// CGWarpMouseCursorPosition generates no mouse event; re-associating the
/// mouse with the cursor avoids the short event suppression after a warp.
@_cdecl("macos_backend_warp_pointer")
public func macos_backend_warp_pointer(_ handle: BackendHandle, x: Int32, y: Int32) -> Int32 {
    let point = CGPoint(x: CGFloat(x), y: CGFloat(y))
    DispatchQueue.main.async {
        CGWarpMouseCursorPosition(point)
        CGAssociateMouseAndMouseCursorPosition(1)
    }
    return BackendResult.success.rawValue
}

/// Create a cursor from a source bitmap and optional mask bitmap (X11
/// CreateCursor). Pixmaps are depth-1 (any non-zero pixel is a 1 bit);
/// colours are 0xRRGGBB. Returns the cursor ID, or 0 on failure.
/// Set a SHAPE region of a top-level window: kind 0 = bounding, 1 = clip,
/// 2 = input; `rects` holds `count` (x, y, width, height) quadruples in
/// X11 content coordinates; a negative count removes the shape.
@_cdecl("macos_backend_set_window_shape")
public func macos_backend_set_window_shape(_ handle: BackendHandle, windowId: Int32, kind: Int32,
                                           rects: UnsafePointer<Int32>?, count: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    var region: [CGRect]? = nil
    if count >= 0 {
        var list: [CGRect] = []
        if let rects = rects {
            for i in 0..<Int(count) {
                list.append(CGRect(x: CGFloat(rects[i * 4]), y: CGFloat(rects[i * 4 + 1]),
                                   width: CGFloat(rects[i * 4 + 2]), height: CGFloat(rects[i * 4 + 3])))
            }
        }
        region = list
    }
    DispatchQueue.main.sync {
        backend.setWindowShape(id: Int(windowId), kind: Int(kind), rects: region)
    }
    return BackendResult.success.rawValue
}

@_cdecl("macos_backend_create_pixmap_cursor")
public func macos_backend_create_pixmap_cursor(_ handle: BackendHandle,
                                               sourceId: Int32, maskId: Int32,
                                               foreground: UInt32, background: UInt32,
                                               xHot: Int32, yHot: Int32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()

    guard let source = backend.readBitmap(Int(sourceId)) else {
        NSLog("create_pixmap_cursor: source pixmap \(sourceId) not found")
        return 0
    }
    var maskBits = [Bool](repeating: true, count: source.bits.count)
    if maskId != 0 {
        guard let mask = backend.readBitmap(Int(maskId)),
              mask.width == source.width, mask.height == source.height else {
            NSLog("create_pixmap_cursor: mask pixmap \(maskId) missing or size mismatch")
            return 0
        }
        maskBits = mask.bits
    }

    let bc = X11BitmapCursor(width: source.width, height: source.height,
                             source: source.bits, mask: maskBits,
                             xHot: Int(xHot), yHot: Int(yHot))
    guard let cursor = backend.buildBitmapCursor(bc, foreground: foreground, background: background) else {
        return 0
    }

    let id = backend.nextId
    backend.nextId += 1
    backend.cursors[id] = cursor
    backend.bitmapCursors[id] = bc
    return Int32(id)
}

/// Change the colours of a cursor (X11 RecolorCursor). Cursors built from
/// pixmaps are rebuilt; system cursors keep their colours.
@_cdecl("macos_backend_recolor_cursor")
public func macos_backend_recolor_cursor(_ handle: BackendHandle, cursorId: Int32,
                                         foreground: UInt32, background: UInt32) -> Int32 {
    let backend = Unmanaged<MacOSBackendImpl>.fromOpaque(handle).takeUnretainedValue()
    let id = Int(cursorId)
    guard let bc = backend.bitmapCursors[id] else {
        return BackendResult.success.rawValue
    }
    guard let newCursor = backend.buildBitmapCursor(bc, foreground: foreground, background: background) else {
        return BackendResult.error.rawValue
    }
    let oldCursor = backend.cursors[id]
    backend.cursors[id] = newCursor

    // Windows using the old cursor switch to the recoloured one
    var updated: [Int] = []
    if let old = oldCursor {
        for (windowId, cursor) in backend.windowCursors where cursor === old {
            backend.windowCursors[windowId] = newCursor
            updated.append(windowId)
        }
    }
    if !updated.isEmpty {
        let windowIds = updated
        DispatchQueue.main.async {
            for windowId in windowIds {
                if let window = backend.windows[windowId], window.isKeyWindow {
                    newCursor.set()
                }
            }
        }
    }
    return BackendResult.success.rawValue
}

// MARK: - Fonts

/// Enumerate the installed fonts with CoreText. Returns a malloc'd UTF-8
/// string (free it with macos_backend_free_string), one font per line:
/// `family \t weight*1000 \t italic(0/1) \t monospace(0/1) \t charWidth \t ascent \t descent`
/// Metrics are for a 12-point instance; charWidth is 0 for proportional fonts.
@_cdecl("macos_backend_list_fonts")
public func macos_backend_list_fonts(_ handle: BackendHandle) -> UnsafeMutablePointer<CChar>? {
    let collection = CTFontCollectionCreateFromAvailableFonts(nil)
    let matching: CFArray? = CTFontCollectionCreateMatchingFontDescriptors(collection)
    guard let array = matching else {
        return strdup("")
    }
    let descriptors = array as NSArray

    var seen = Set<String>()
    var lines: [String] = []
    for item in descriptors {
        let descriptor = item as! CTFontDescriptor
        guard let family = CTFontDescriptorCopyAttribute(descriptor, kCTFontFamilyNameAttribute) as? String,
              !family.isEmpty, !family.hasPrefix(".") else {
            continue
        }
        var symbolic: UInt32 = 0
        var weight: Double = 0
        if let traits = CTFontDescriptorCopyAttribute(descriptor, kCTFontTraitsAttribute) as? NSDictionary {
            if let s = traits[kCTFontSymbolicTrait as String] as? NSNumber {
                symbolic = s.uint32Value
            }
            if let w = traits[kCTFontWeightTrait as String] as? NSNumber {
                weight = w.doubleValue
            }
        }
        let italic = symbolic & 1 != 0          // kCTFontTraitItalic
        let monospace = symbolic & (1 << 10) != 0 // kCTFontTraitMonoSpace
        let weightMilli = Int((weight * 1000.0).rounded())

        let cleanFamily = family.replacingOccurrences(of: "\t", with: " ")
            .replacingOccurrences(of: "\n", with: " ")
        let key = "\(cleanFamily)|\(weightMilli)|\(italic)"
        if seen.contains(key) {
            continue
        }
        seen.insert(key)

        let font = CTFontCreateWithFontDescriptor(descriptor, 12.0, nil)
        let ascent = Int(CTFontGetAscent(font).rounded(.up))
        let descent = Int(CTFontGetDescent(font).rounded(.up))
        var charWidth = 0
        if monospace {
            var chars: [UniChar] = [0x4D] // "M"
            var glyphs: [CGGlyph] = [0]
            if CTFontGetGlyphsForCharacters(font, &chars, &glyphs, 1) {
                let advance = CTFontGetAdvancesForGlyphs(font, .horizontal, &glyphs, nil, 1)
                charWidth = Int(advance.rounded())
            }
        }
        lines.append("\(cleanFamily)\t\(weightMilli)\t\(italic ? 1 : 0)\t\(monospace ? 1 : 0)\t\(charWidth)\t\(ascent)\t\(descent)")
    }
    return strdup(lines.joined(separator: "\n"))
}

/// Free a string returned by macos_backend_list_fonts
@_cdecl("macos_backend_free_string")
public func macos_backend_free_string(_ ptr: UnsafeMutablePointer<CChar>?) {
    free(ptr)
}

// MARK: - Clipboard (NSPasteboard)

/// Run `body` on the main (AppKit) thread and return its result
private func clipboardOnMain<T>(_ body: () -> T) -> T {
    if Thread.isMainThread {
        return body()
    }
    return DispatchQueue.main.sync(execute: body)
}

/// Current changeCount of the general pasteboard
@_cdecl("macos_backend_clipboard_change_count")
public func macos_backend_clipboard_change_count() -> Int64 {
    return clipboardOnMain { () -> Int64 in Int64(NSPasteboard.general.changeCount) }
}

/// Replace the general pasteboard contents with UTF-8 `text`.
/// Returns the new changeCount, or -1 on failure.
@_cdecl("macos_backend_clipboard_set_text")
public func macos_backend_clipboard_set_text(_ text: UnsafePointer<CChar>) -> Int64 {
    let string = String(cString: text)
    return clipboardOnMain { () -> Int64 in
        let pasteboard = NSPasteboard.general
        X11PasteboardPromises.shared.newGeneration()
        pasteboard.clearContents()
        if !pasteboard.setString(string, forType: .string) {
            return -1
        }
        return Int64(pasteboard.changeCount)
    }
}

/// State of the lazy (promised) pasteboard offers made for X selection
/// owners. An offer puts an NSPasteboardItem with a data provider on the
/// general pasteboard; when an application asks for the text, the
/// provider (called on the main thread) raises `requested`, which Rust
/// polls without touching the main thread, and waits (bounded, running the
/// main run loop so DispatchQueue.main work of the server threads goes on)
/// until Rust provides the text fetched from the X owner.
final class X11PasteboardPromises {
    static let shared = X11PasteboardPromises()

    private let lock = NSLock()
    /// Generation of the current offer (stale providers answer nothing)
    private var generation = 0
    private var active = false
    private var requested = false
    private var waiting = false
    private var answered = false
    private var answer: String? = nil
    /// Text provided for the current offer (answers later requests)
    private var cached: String? = nil
    /// Data provider of the current offer, kept alive here (main thread only)
    var currentProvider: X11PasteboardProvider? = nil

    /// Start a new offer (or end the current one); returns its generation
    @discardableResult
    func newGeneration(active: Bool = false) -> Int {
        lock.lock()
        defer { lock.unlock() }
        generation += 1
        self.active = active
        requested = false
        cached = nil
        if waiting {
            answered = true
            answer = nil
        }
        return generation
    }

    func finished(generation g: Int) {
        lock.lock()
        if g == generation {
            active = false
            cached = nil
        }
        lock.unlock()
    }

    func takeRequest() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        let r = requested
        requested = false
        return r
    }

    func provide(_ text: String?) {
        lock.lock()
        if active, let t = text {
            cached = t
        }
        if waiting {
            answered = true
            answer = text
        }
        lock.unlock()
    }

    /// Text for a provider of generation `g` (nil = none)
    func text(forGeneration g: Int, timeout: TimeInterval) -> String? {
        lock.lock()
        if g != generation || !active {
            lock.unlock()
            return nil
        }
        if let text = cached {
            lock.unlock()
            return text
        }
        waiting = true
        answered = false
        answer = nil
        requested = true
        lock.unlock()
        let deadline = Date(timeIntervalSinceNow: timeout)
        while Date() < deadline {
            lock.lock()
            let done = answered
            lock.unlock()
            if done {
                break
            }
            if !RunLoop.current.run(mode: .default, before: Date(timeIntervalSinceNow: 0.01)) {
                Thread.sleep(forTimeInterval: 0.005)
            }
        }
        lock.lock()
        let text = answered ? answer : nil
        waiting = false
        requested = false
        answered = false
        answer = nil
        lock.unlock()
        if text == nil {
            NSLog("X11Anywhere: no text from the X selection owner for a pasteboard request")
        }
        return text
    }
}

/// Data provider of one lazy offer
final class X11PasteboardProvider: NSObject, NSPasteboardItemDataProvider {
    let generation: Int

    init(generation: Int) {
        self.generation = generation
    }

    func pasteboard(_ pasteboard: NSPasteboard?, item: NSPasteboardItem,
                    provideDataForType type: NSPasteboard.PasteboardType) {
        if let text = X11PasteboardPromises.shared.text(forGeneration: generation, timeout: 5.0) {
            item.setString(text, forType: type)
        }
    }

    func pasteboardFinishedWithDataProvider(_ pasteboard: NSPasteboard) {
        X11PasteboardPromises.shared.finished(generation: generation)
    }
}

/// Put a promise for text on the general pasteboard (lazy offer of an X
/// selection). Returns the new changeCount, or -1 on failure.
@_cdecl("macos_backend_clipboard_offer")
public func macos_backend_clipboard_offer() -> Int64 {
    return clipboardOnMain { () -> Int64 in
        let promises = X11PasteboardPromises.shared
        let pasteboard = NSPasteboard.general
        promises.newGeneration()
        pasteboard.clearContents()
        let provider = X11PasteboardProvider(generation: promises.newGeneration(active: true))
        promises.currentProvider = provider
        let item = NSPasteboardItem()
        if !item.setDataProvider(provider, forTypes: [.string]) || !pasteboard.writeObjects([item]) {
            promises.newGeneration()
            return -1
        }
        return Int64(pasteboard.changeCount)
    }
}

/// 1 if an application asked for the text of the lazy offer since the
/// last call (does not use the main thread)
@_cdecl("macos_backend_clipboard_take_request")
public func macos_backend_clipboard_take_request() -> Int32 {
    return X11PasteboardPromises.shared.takeRequest() ? 1 : 0
}

/// Text of the lazy offer (NULL = unavailable); wakes a waiting request
/// (does not use the main thread)
@_cdecl("macos_backend_clipboard_provide")
public func macos_backend_clipboard_provide(_ text: UnsafePointer<CChar>?) {
    X11PasteboardPromises.shared.provide(text.map { String(cString: $0) })
}

/// End the lazy offer; clears the pasteboard if it still holds the offer
/// made at `changeCount`. Returns the new changeCount, or -1 when another
/// application owns the pasteboard by now.
@_cdecl("macos_backend_clipboard_withdraw")
public func macos_backend_clipboard_withdraw(_ changeCount: Int64) -> Int64 {
    X11PasteboardPromises.shared.newGeneration()
    return clipboardOnMain { () -> Int64 in
        let pasteboard = NSPasteboard.general
        if Int64(pasteboard.changeCount) != changeCount {
            return -1
        }
        pasteboard.clearContents()
        return Int64(pasteboard.changeCount)
    }
}

/// Text on the general pasteboard as a malloc'd UTF-8 string (free it with
/// macos_backend_free_string), or NULL when it holds no text
@_cdecl("macos_backend_clipboard_get_text")
public func macos_backend_clipboard_get_text() -> UnsafeMutablePointer<CChar>? {
    let text = clipboardOnMain { () -> String? in NSPasteboard.general.string(forType: .string) }
    guard let string = text else {
        return nil
    }
    return strdup(string)
}

// MARK: - Run Loop

/// Run the NSApplication event loop. This function never returns.
/// Call this from the main thread instead of CFRunLoopRun() to ensure
/// that NSApplication events are properly processed.
@_cdecl("macos_backend_run_app")
public func macos_backend_run_app() {
    NSLog("macos_backend_run_app: starting NSApplication.run()")
    let app = NSApplication.shared

    // Make sure the app is properly set up
    if app.delegate == nil {
        app.delegate = X11AppDelegate.shared
    }

    if !app.isRunning {
        app.finishLaunching()
    }

    app.activate(ignoringOtherApps: true)

    // Run the application - this will block and process events
    app.run()
}
