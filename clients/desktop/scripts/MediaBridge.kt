package app.sona.messenger

// SONA-MEDIA — installed by scripts/harden-android.sh; re-run the script after
// regenerating gen/android. The Rust side (src-tauri/src/android_media.rs) drives this
// object over JNI; keep names/signatures in sync.
//
// Camera and screen frames are pushed into Rust (`nativeVideoFrame`) where the
// client-core engine encodes, pads, and end-to-end encrypts them — nothing here
// touches the network. Capture runs only between explicit start/stop calls, which the
// Rust side issues when the user toggles a track.
//
// Screen share uses MediaProjection, which on Android 10+ must run inside a foreground
// service with type `mediaProjection` (declared by harden-android.sh). System-audio
// share uses AudioPlaybackCapture (Android 10+), which rides the same projection.
//
// Note on FLAG_SECURE: Sona's own window carries FLAG_SECURE, so in a shared screen
// the Sona app itself appears black. That is deliberate — screen share can never leak
// your own chats.

import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.PixelFormat
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.AudioAttributes
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.AudioTrack
import android.media.Image
import android.media.ImageReader
import android.media.MediaRecorder
import android.media.Ringtone
import android.media.RingtoneManager
import android.media.ToneGenerator
import android.media.audiofx.AcousticEchoCanceler
import android.media.audiofx.AutomaticGainControl
import android.media.audiofx.NoiseSuppressor
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.util.DisplayMetrics

object MediaBridge {
  private const val REQ_SCREEN = 44071
  private const val REQ_CAMERA_PERM = 44072
  private const val REQ_MIC_PERM = 44073
  /// Track ids — must match client-core's `media::Track`.
  private const val TRACK_CAMERA = 1
  private const val TRACK_SCREEN = 2

  // Frames/PCM into Rust. `rgba=true` → packed RGBA (Rust converts + decimates);
  // `rgba=false` → already-packed planar I420. `rot` = degrees CLOCKWISE Rust must
  // rotate the frame so it displays upright (camera sensors are landscape-mounted;
  // screen frames pass 0).
  @JvmStatic external fun nativeVideoFrame(track: Int, width: Int, height: Int, rgba: Boolean, rot: Int, data: ByteArray)
  // 48 kHz stereo interleaved PCM16, little-endian bytes, any length.
  @JvmStatic external fun nativeSystemAudio(pcm: ByteArray)
  // 48 kHz MONO PCM16 little-endian from the voice-call mic (VOICE_COMMUNICATION
  // source, hardware AEC/NS/AGC attached) — exact 20 ms frames (1920 bytes).
  @JvmStatic external fun nativeVoiceAudio(pcm: ByteArray)
  // Pulls one 20 ms playout frame (1920 bytes, mono PCM16 LE) from Rust into `out`;
  // returns the bytes written, or 0 when nothing is buffered (write silence instead).
  @JvmStatic external fun nativeVoicePlayoutFrame(out: ByteArray): Int
  // The AudioTrack ran dry: its buffer — and with it the jitter cushion the Rust pump
  // built — is gone, so the pump must build a new (deeper) one instead of resuming a
  // frame at a time into an empty track. `getUnderrunCount` is the only honest signal
  // here: the writer below blocks, so from Rust a starving track and a healthy one look
  // exactly alike.
  @JvmStatic external fun nativeVoicePlayoutUnderrun()
  // A capture of ours stopped without the user turning it off: the screen-share consent
  // declined, the projection stopped from the system's own UI or never granted, the camera
  // permission refused, the camera unopenable. Rust turns the call's switch off, as the
  // button would, and tells the page — which otherwise kept the button lit and the tile
  // on "starting…". `track`: TRACK_CAMERA or TRACK_SCREEN; `declined`: the user said no
  // (rather than it failing). Rust: `android_media.rs`, `..._nativeCaptureLost`.
  @JvmStatic external fun nativeCaptureLost(track: Int, declined: Boolean)

  /** Call-audio route changed (device plugged/unplugged, auto-switch): JSON of
   *  audioRoutesJson, pushed so the in-call UI adapts live. */
  @JvmStatic external fun nativeAudioRoute(json: String)
  // Hands the JavaVM + activity to Rust's ndk-context (tao/wry no longer do this;
  // the Keystore device-key binding and the biometric gate depend on it). Called
  // from MainActivity.onCreate right after the native library is loaded.
  @JvmStatic external fun nativeInitAndroidContext(activity: Activity)

  // SONA-CONTEXT-SPLIT — the live-activity slot (docs/NOTIFICATIONS.md §4.3): onCreate/onResume pass
  // the activity, onDestroy passes null. ndk-context itself holds the APPLICATION
  // context (installed by SonaApp) so headless flows keep working.
  @JvmStatic external fun nativeSetActivity(activity: Activity?)

  private fun ui(f: () -> Unit) = Handler(Looper.getMainLooper()).post { f() }

  /**
   * Native (cpal) mic capture for calls bypasses the WebView, so nothing ever raises the
   * RECORD_AUDIO runtime prompt for it. Rust calls this before opening the mic: no-op
   * when already granted, otherwise the system dialog appears and the user retries.
   */
  @JvmStatic
  fun ensureMic(activity: Activity) {
    ui {
      if (activity.checkSelfPermission(android.Manifest.permission.RECORD_AUDIO)
        != PackageManager.PERMISSION_GRANTED
      ) {
        activity.requestPermissions(
          arrayOf(android.Manifest.permission.RECORD_AUDIO), REQ_MIC_PERM
        )
      }
    }
  }

  // ── Camera (Camera2, front lens, ~VGA YUV) ────────────────────────────────────

  private var camDevice: CameraDevice? = null
  private var camSession: CameraCaptureSession? = null
  private var camReader: ImageReader? = null
  private var camThread: HandlerThread? = null
  @Volatile private var camWanted = false
  private var camRetries = 0
  private const val CAM_RETRIES = 8
  private const val CAM_RETRY_MS = 500L

  @JvmStatic
  fun startCamera(activity: Activity) {
    camWanted = true
    camRetries = 0
    ui {
      if (activity.checkSelfPermission(android.Manifest.permission.CAMERA)
        != PackageManager.PERMISSION_GRANTED
      ) {
        // First use: ask. A grant starts the camera from `onPermissionResult` (the Rust
        // side keeps the toggle on meanwhile); a refusal turns the toggle off.
        activity.requestPermissions(arrayOf(android.Manifest.permission.CAMERA), REQ_CAMERA_PERM)
        return@ui
      }
      if (camDevice != null || !camWanted) return@ui
      try {
        openCamera(activity)
      } catch (e: Exception) {
        android.util.Log.w("SonaMedia", "camera start failed: $e")
        retryCamera(activity)
      }
    }
  }

  /**
   * The camera HAL refuses transiently (another app releasing it, thermal, coming back
   * from background mid-call) — without a retry the toggle silently never starts and
   * the user waits forever. Bounded ladder; success resets it.
   */
  private fun retryCamera(activity: Activity) {
    if (!camWanted) return
    if (camRetries >= CAM_RETRIES) {
      // Out of retries: the camera is not coming. Said, so the switch goes off.
      camWanted = false
      nativeCaptureLost(TRACK_CAMERA, false)
      return
    }
    camRetries++
    Handler(Looper.getMainLooper()).postDelayed({
      if (camWanted && camDevice == null) {
        try {
          openCamera(activity)
        } catch (e: Exception) {
          android.util.Log.w("SonaMedia", "camera retry $camRetries failed: $e")
          retryCamera(activity)
        }
      }
    }, CAM_RETRY_MS)
  }

  @JvmStatic
  fun stopCamera() {
    camWanted = false
    ui {
      camSession?.close(); camSession = null
      camDevice?.close(); camDevice = null
      camReader?.close(); camReader = null
      camThread?.quitSafely(); camThread = null
    }
  }

  private fun openCamera(activity: Activity) {
    val mgr = activity.getSystemService(CameraManager::class.java) ?: return
    val id = mgr.cameraIdList.firstOrNull { cid ->
      mgr.getCameraCharacteristics(cid)
        .get(CameraCharacteristics.LENS_FACING) == CameraCharacteristics.LENS_FACING_FRONT
    } ?: mgr.cameraIdList.firstOrNull() ?: run {
      // No camera on this device at all.
      camWanted = false
      nativeCaptureLost(TRACK_CAMERA, false)
      return
    }

    // Camera sensors are landscape-mounted: compute the clockwise rotation that makes
    // the frame upright for the current display orientation (Camera2's JPEG-orientation
    // formula, which applies to the raw buffer). Do NOT use the preview-transform
    // variant that inverts for front lenses — that compensates for a mirroring the
    // display pipeline adds, which raw frames don't get (found on-device: front camera
    // came out 180° off). Front video stays mirrored, the selfie convention.
    // Rust rotates the I420 planes.
    val chars = mgr.getCameraCharacteristics(id)
    val sensor = chars.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 0
    val front =
      chars.get(CameraCharacteristics.LENS_FACING) == CameraCharacteristics.LENS_FACING_FRONT
    @Suppress("DEPRECATION")
    val dispRot = when (activity.windowManager.defaultDisplay.rotation) {
      android.view.Surface.ROTATION_90 -> 90
      android.view.Surface.ROTATION_180 -> 180
      android.view.Surface.ROTATION_270 -> 270
      else -> 0
    }
    val rot = if (front) (sensor + dispRot) % 360
              else (sensor - dispRot + 360) % 360

    val thread = HandlerThread("sona-camera").apply { start() }
    camThread = thread
    val handler = Handler(thread.looper)
    // 640x480 YUV_420_888 is universally supported; the engine's encoder target.
    val reader = ImageReader.newInstance(640, 480, android.graphics.ImageFormat.YUV_420_888, 3)
    camReader = reader
    reader.setOnImageAvailableListener({ r ->
      val img = r.acquireLatestImage() ?: return@setOnImageAvailableListener
      try {
        if (camWanted) nativeVideoFrame(TRACK_CAMERA, img.width, img.height, false, rot, yuv420ToI420(img))
      } finally {
        img.close()
      }
    }, handler)

    @Suppress("MissingPermission")
    mgr.openCamera(id, object : CameraDevice.StateCallback() {
      override fun onOpened(device: CameraDevice) {
        if (!camWanted) { device.close(); return }
        camRetries = 0
        camDevice = device
        val req = device.createCaptureRequest(CameraDevice.TEMPLATE_PREVIEW)
        req.addTarget(reader.surface)
        @Suppress("DEPRECATION")
        device.createCaptureSession(listOf(reader.surface),
          object : CameraCaptureSession.StateCallback() {
            override fun onConfigured(session: CameraCaptureSession) {
              if (!camWanted) { session.close(); return }
              camSession = session
              session.setRepeatingRequest(req.build(), null, handler)
            }
            override fun onConfigureFailed(session: CameraCaptureSession) {
              ui { retryCamera(activity) }
            }
          }, handler)
      }
      override fun onDisconnected(device: CameraDevice) {
        device.close()
        ui { if (camDevice === device) camDevice = null; retryCamera(activity) }
      }
      override fun onError(device: CameraDevice, error: Int) {
        device.close()
        ui { if (camDevice === device) camDevice = null; retryCamera(activity) }
      }
    }, handler)
  }

  /** Repack YUV_420_888 (any row/pixel stride, planar or semi-planar) to tight I420. */
  private fun yuv420ToI420(img: Image): ByteArray {
    val w = img.width; val h = img.height
    val out = ByteArray(w * h * 3 / 2)
    var o = 0
    val y = img.planes[0]
    for (row in 0 until h) {
      y.buffer.position(row * y.rowStride)
      y.buffer.get(out, o, w); o += w
    }
    for (p in intArrayOf(1, 2)) {
      val pl = img.planes[p]
      val cw = w / 2; val ch = h / 2
      val rowBuf = ByteArray(pl.rowStride)
      for (row in 0 until ch) {
        pl.buffer.position(row * pl.rowStride)
        val len = minOf(pl.rowStride, pl.buffer.remaining())
        pl.buffer.get(rowBuf, 0, len)
        for (col in 0 until cw) out[o++] = rowBuf[col * pl.pixelStride]
      }
    }
    return out
  }

  // ── Screen share (MediaProjection + VirtualDisplay) ───────────────────────────

  @Volatile private var projection: MediaProjection? = null
  private var vDisplay: VirtualDisplay? = null
  @Volatile private var screenReader: ImageReader? = null
  private var screenThread: HandlerThread? = null
  @Volatile private var screenWanted = false
  @Volatile private var audioWanted = false
  private var audioRecord: AudioRecord? = null
  private var audioThread: Thread? = null

  /** User toggled screen share on: ask the OS for consent (system dialog). */
  @JvmStatic
  fun startScreen(activity: Activity) {
    screenWanted = true
    ui {
      if (projection != null) return@ui
      val mpm = activity.getSystemService(MediaProjectionManager::class.java) ?: return@ui
      @Suppress("DEPRECATION")
      activity.startActivityForResult(mpm.createScreenCaptureIntent(), REQ_SCREEN)
    }
  }

  @JvmStatic
  // A Context, not an Activity: a call can end — the peer hangs up, the network gives up —
  // with no Activity alive (the app in the background, the task swiped away), and the
  // projection and its foreground service must stop then too. Stopping a service is
  // anything's job that is a Context; only *starting* a share needs the Activity (the
  // consent dialog).
  fun stopScreen(ctx: Context) {
    screenWanted = false
    audioWanted = false
    ui {
      stopAudioCapture()
      displayListener?.let { (dm, l) -> dm.unregisterDisplayListener(l) }; displayListener = null
      vDisplay?.release(); vDisplay = null
      screenReader?.close(); screenReader = null
      projection?.stop(); projection = null
      screenThread?.quitSafely(); screenThread = null; screenHandler = null
      ctx.stopService(Intent(ctx, MediaProjectionService::class.java))
    }
  }

  /** MainActivity forwards its onActivityResult here (injected by harden-android.sh). */
  @JvmStatic
  fun onActivityResult(activity: Activity, requestCode: Int, resultCode: Int, data: Intent?) {
    if (requestCode != REQ_SCREEN) return
    if (!screenWanted) return
    if (resultCode != Activity.RESULT_OK || data == null) {
      // The consent dialog was declined (or dismissed): no share is coming. Said, so the
      // switch goes off rather than staying lit with nothing behind it.
      screenWanted = false
      nativeCaptureLost(TRACK_SCREEN, true)
      return
    }
    // Android 10+: the projection may only be created from a foreground service of
    // type mediaProjection — start it and continue there.
    MediaProjectionService.consent = Pair(resultCode, data)
    val svc = Intent(activity, MediaProjectionService::class.java)
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) activity.startForegroundService(svc)
    else activity.startService(svc)
  }

  /** Called by the service once it is in the foreground. */
  internal fun beginProjection(service: Service, resultCode: Int, data: Intent) {
    if (!screenWanted) return
    val mpm = service.getSystemService(MediaProjectionManager::class.java) ?: return
    val mp = mpm.getMediaProjection(resultCode, data) ?: run {
      // Consent given and still no projection: the share is not coming. (Rust's stop
      // takes the foreground service down with it.)
      screenWanted = false
      nativeCaptureLost(TRACK_SCREEN, false)
      return
    }
    projection = mp
    contentSized = false
    // Every callback below is delivered on this (main) thread, where `stopScreen` tears
    // the share down too: the virtual display and its reader change hands on one thread.
    mp.registerCallback(object : MediaProjection.Callback() {
      override fun onStop() {
        // Stopped by the system or from its own UI ("stop sharing"), not by us:
        // `stopScreen` clears `screenWanted` before it stops the projection, and
        // `projection` after — so our own stop never reports itself.
        val bySystem = screenWanted && projection === mp
        screenWanted = false; audioWanted = false
        if (bySystem) nativeCaptureLost(TRACK_SCREEN, false)
      }

      // Android 14+: the size of what is being captured — the whole display, or the one
      // app chosen in the consent dialog — at the start and whenever it changes (the
      // phone turned sideways, the app's window resized). The truth for both kinds of
      // capture, so from here on it is the only thing that resizes the share.
      override fun onCapturedContentResize(width: Int, height: Int) {
        if (projection !== mp) return
        contentSized = true
        resizeShare(width, height, "content")
      }
    }, null)

    val dm: DisplayMetrics = service.resources.displayMetrics
    shareDpi = dm.densityDpi
    val (dw, dh) = displaySize(service) ?: Pair(dm.widthPixels, dm.heightPixels)
    val (w, h) = shareSize(dw, dh)

    val thread = HandlerThread("sona-screen").apply { start() }
    screenThread = thread
    val handler = Handler(thread.looper)
    screenHandler = handler
    val reader = newScreenReader(w, h, handler)
    screenReader = reader
    vDisplay = mp.createVirtualDisplay(
      "sona-share", w, h, shareDpi,
      DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR, reader.surface, null, handler
    )
    // Before Android 14 nothing tells a projection its content changed size: follow the
    // display itself. (On 14+ the projection's own callback above takes over at once.)
    displayListener?.let { (m, l) -> m.unregisterDisplayListener(l) }; displayListener = null
    val dmgr = service.getSystemService(DisplayManager::class.java)
    if (dmgr != null) {
      val appCtx = service.applicationContext
      val listener = object : DisplayManager.DisplayListener {
        override fun onDisplayAdded(displayId: Int) {}
        override fun onDisplayRemoved(displayId: Int) {}
        override fun onDisplayChanged(displayId: Int) {
          if (displayId != android.view.Display.DEFAULT_DISPLAY) return
          if (projection !== mp || contentSized) return
          val (nw, nh) = displaySize(appCtx) ?: return
          resizeShare(nw, nh, "display")
        }
      }
      dmgr.registerDisplayListener(listener, null)
      displayListener = Pair(dmgr, listener)
    }
    if (audioWanted) startAudioCapture()
  }

  // The share follows the screen it captures. The virtual display was once sized at
  // consent and never again, so a phone turned sideways sent its landscape picture shrunk
  // into the old portrait frame, black above and below, for as long as the share ran.
  // Now a new size gets a new virtual display size and a reader of that size; the engine
  // sees frames of the new size, starts its encoder again at that size with a keyframe,
  // and the viewer's picture takes the new shape.
  private var screenHandler: Handler? = null
  private var shareDpi = 0
  @Volatile private var contentSized = false
  private var displayListener: Pair<DisplayManager, DisplayManager.DisplayListener>? = null

  /** The default display's full size as it stands now (rotation included), or null. */
  private fun displaySize(ctx: Context): Pair<Int, Int>? {
    val d = ctx.getSystemService(DisplayManager::class.java)
      ?.getDisplay(android.view.Display.DEFAULT_DISPLAY) ?: return null
    val p = android.graphics.Point()
    @Suppress("DEPRECATION")
    d.getRealSize(p)
    return if (p.x > 0 && p.y > 0) Pair(p.x, p.y) else null
  }

  /** What the virtual display is sized at for content of `w`×`h`: at most 1280 wide —
   * keeps the RGBA copies tractable on phones (the Rust side bounds the longer side). */
  private fun shareSize(w0: Int, h0: Int): Pair<Int, Int> {
    var w = w0; var h = h0
    while (w > 1280) { w /= 2; h /= 2 }
    return Pair(w and 1.inv(), h and 1.inv())
  }

  private fun newScreenReader(w: Int, h: Int, handler: Handler): ImageReader {
    val reader = ImageReader.newInstance(w, h, PixelFormat.RGBA_8888, 3)
    var last = 0L
    reader.setOnImageAvailableListener({ r ->
      // A reader just replaced by a resize: its last frames are dropped with it.
      if (r !== screenReader) return@setOnImageAvailableListener
      val img = r.acquireLatestImage() ?: return@setOnImageAvailableListener
      try {
        val now = android.os.SystemClock.uptimeMillis()
        if (screenWanted && now - last >= 90) { // ≈10 fps toward the encoder
          last = now
          val plane = img.planes[0]
          val rowStride = plane.rowStride
          val tight = ByteArray(img.width * img.height * 4)
          if (rowStride == img.width * 4) {
            plane.buffer.get(tight, 0, tight.size.coerceAtMost(plane.buffer.remaining()))
          } else {
            for (row in 0 until img.height) {
              plane.buffer.position(row * rowStride)
              plane.buffer.get(tight, row * img.width * 4, img.width * 4)
            }
          }
          nativeVideoFrame(TRACK_SCREEN, img.width, img.height, true, 0, tight)
        }
      } finally {
        img.close()
      }
    }, handler)
    return reader
  }

  /** Main thread. Content of `cw`×`ch` is now on screen: resize the share to it. */
  private fun resizeShare(cw: Int, ch: Int, why: String) {
    if (cw <= 0 || ch <= 0 || !screenWanted) return
    val vd = vDisplay ?: return
    val old = screenReader ?: return
    val handler = screenHandler ?: return
    val (w, h) = shareSize(cw, ch)
    if (w < 16 || h < 16 || (w == old.width && h == old.height)) return
    android.util.Log.i("SonaMedia", "share resized to ${w}x$h ($why ${cw}x$ch)")
    val reader = newScreenReader(w, h, handler)
    screenReader = reader
    vd.resize(w, h, shareDpi)
    vd.surface = reader.surface
    // Closed on its own thread, after any frame callback of it already queued there.
    handler.post { old.close() }
    // The capture sends a frame only when what it shows changes. A single app that sits
    // still after turning can leave the last frame sent one taken mid-turn (seen on
    // Android 16: the landscape picture still at the portrait scale, cropped, until the
    // app next drew). Once the turn has settled, detach and re-attach the reader: the
    // platform composes the capture afresh into it, at the new size, whether or not
    // anything moved. Same size, so the encoder carries on; one extra frame.
    val gen = ++resizeGen
    for (delay in longArrayOf(1000L, 3000L)) {
      mainHandler.postDelayed({
        if (gen == resizeGen && screenWanted && vDisplay === vd && screenReader === reader) {
          vd.surface = null
          vd.surface = reader.surface
        }
      }, delay)
    }
  }
  private var resizeGen = 0
  private val mainHandler by lazy { Handler(Looper.getMainLooper()) }

  // ── System audio (AudioPlaybackCapture, rides the projection) ─────────────────

  @JvmStatic
  fun startScreenAudio() {
    audioWanted = true
    ui { if (projection != null) startAudioCapture() }
  }

  @JvmStatic
  fun stopScreenAudio() {
    audioWanted = false
    ui { stopAudioCapture() }
  }

  private fun startAudioCapture() {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) return
    val mp = projection ?: return
    if (audioRecord != null) return
    try {
      val cfg = AudioPlaybackCaptureConfiguration.Builder(mp)
        .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
        .addMatchingUsage(AudioAttributes.USAGE_GAME)
        .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
        .build()
      val fmt = AudioFormat.Builder()
        .setSampleRate(48_000)
        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
        .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
        .build()
      val rec = AudioRecord.Builder()
        .setAudioFormat(fmt)
        .setAudioPlaybackCaptureConfig(cfg)
        .setBufferSizeInBytes(48_000 / 5 * 4) // 200 ms of stereo PCM16
        .build()
      audioRecord = rec
      rec.startRecording()
      audioThread = Thread({
        val buf = ByteArray(1920 * 2) // one 20 ms stereo frame
        while (audioWanted && audioRecord === rec) {
          val n = rec.read(buf, 0, buf.size)
          if (n > 0) nativeSystemAudio(buf.copyOf(n))
        }
      }, "sona-sysaudio").apply { start() }
    } catch (e: Exception) {
      android.util.Log.w("SonaMedia", "playback capture failed: $e")
    }
  }

  private fun stopAudioCapture() {
    val rec = audioRecord ?: return
    audioRecord = null
    try { rec.stop() } catch (_: Exception) {}
    rec.release()
    audioThread = null
  }

  // ── Voice-call microphone (VOICE_COMMUNICATION + hardware AEC/NS/AGC) ──────────
  //
  // cpal's AAudio input opens the mic with the generic preset, which BYPASSES the
  // platform acoustic echo canceller — loudspeaker → mic feedback then builds into
  // static within seconds of a phone↔phone call (found on-device). Capturing with the
  // VOICE_COMMUNICATION source plus the platform audio effects is how every telephony
  // app gets echo-free audio: the AEC is tuned per device by the OEM against its own
  // speaker/mic pair. Frames go to Rust (`nativeVoiceAudio`) and replace the cpal
  // input on Android (audio.rs). MODE_IN_COMMUNICATION additionally switches routing
  // to the earpiece (echo-safe) — the speakerphone toggle below opts back into the
  // loudspeaker, against which the AEC still runs.
  //
  // startVoiceMic / startVoicePlayout are "ensure alive", not plain starts: they are
  // safe (and cheap) to re-issue on a live call. The Rust pump re-kicks them when the
  // mic goes quiet, which recovers every observed one-way-silence mode:
  //  * RECORD_AUDIO granted mid-call → onPermissionResult restarts the mic;
  //  * AudioRecord/AudioTrack killed by a routing change (ERROR_DEAD_OBJECT on some
  //    ROMs when toggling earpiece↔speaker) → detected and rebuilt in place;
  //  * transient HAL refusal right after the MODE_IN_COMMUNICATION switch → bounded
  //    retries with a short backoff.

  private var voiceRecord: AudioRecord? = null
  private var voiceThread: Thread? = null
  @Volatile private var voiceWanted = false
  private var voiceCtx: Context? = null
  /** One permission prompt per call — re-kicks must not spam the dialog. */
  private var micPromptShown = false
  private var voiceAec: AcousticEchoCanceler? = null
  private var voiceNs: NoiseSuppressor? = null
  private var voiceAgc: AutomaticGainControl? = null
  /** Desired platform NoiseSuppressor state (UI toggle; default on). */
  @Volatile private var voiceNsWanted = true
  private const val VOICE_RETRIES = 3
  private const val VOICE_RETRY_MS = 200L

  /** Live + persisted-for-next-call noise-suppression toggle (Rust bridges the UI). */
  @JvmStatic
  fun setVoiceNoiseSuppression(on: Boolean) {
    voiceNsWanted = on
    ui { voiceNs?.enabled = on }
  }

  /** MainActivity forwards onRequestPermissionsResult here (injected by harden-android.sh). */
  @JvmStatic
  fun onPermissionResult(activity: Activity, requestCode: Int) {
    if (requestCode == REQ_CAMERA_PERM) {
      if (!camWanted) return
      if (activity.checkSelfPermission(android.Manifest.permission.CAMERA)
        == PackageManager.PERMISSION_GRANTED
      ) {
        startCamera(activity) // granted mid-call: the camera starts now
      } else {
        camWanted = false
        nativeCaptureLost(TRACK_CAMERA, true)
      }
      return
    }
    if (requestCode != REQ_MIC_PERM) return
    if (voiceWanted &&
      activity.checkSelfPermission(android.Manifest.permission.RECORD_AUDIO)
      == PackageManager.PERMISSION_GRANTED
    ) {
      // Granted mid-call: the mic starts now instead of staying dead until re-dial.
      ui { ensureVoiceMic(0) }
    }
  }

  @JvmStatic
  fun startVoiceMic(activity: Activity) {
    voiceWanted = true
    voiceCtx = activity.applicationContext
    // Before anything else, and from here specifically: this is the one call-audio entry
    // point that always has an `Activity`, so the app is in the foreground and the service
    // is allowed to take while-in-use microphone access with it. Started anywhere in the
    // background it would get none, and the mic would die on the next screen lock.
    CallAudioService.start(activity)
    ui {
      if (activity.checkSelfPermission(android.Manifest.permission.RECORD_AUDIO)
        != PackageManager.PERMISSION_GRANTED
      ) {
        if (!micPromptShown) {
          micPromptShown = true
          activity.requestPermissions(
            arrayOf(android.Manifest.permission.RECORD_AUDIO), REQ_MIC_PERM
          )
        }
        beginRouteSession(activity) // routing matters even before the mic permission
        return@ui // resumed from onPermissionResult if granted
      }
      ensureVoiceMic(0)
      beginRouteSession(activity)
      // Arm proximity for the route this call actually starts on. `applyRoute` keeps it
      // honest from here — it fires on every later change, including the automatic ones
      // (a headset arriving or leaving), so this only has to get the opening state right.
      CallAudioService.setProximityActive(!isSpeakerphoneOn(activity))
    }
  }

  /** Main thread only. No-op while a record is healthily recording; rebuilds otherwise. */
  private fun ensureVoiceMic(attempt: Int) {
    if (!voiceWanted) return
    val ctx = voiceCtx ?: return
    voiceRecord?.let {
      if (it.recordingState == AudioRecord.RECORDSTATE_RECORDING) return
      releaseVoiceMic() // died (route change / HAL restart) — rebuild below
    }
    val am = ctx.getSystemService(Context.AUDIO_SERVICE) as AudioManager
    am.mode = AudioManager.MODE_IN_COMMUNICATION
    try {
      val fmt = AudioFormat.Builder()
        .setSampleRate(48_000)
        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
        .setChannelMask(AudioFormat.CHANNEL_IN_MONO)
        .build()
      val rec = AudioRecord.Builder()
        .setAudioSource(MediaRecorder.AudioSource.VOICE_COMMUNICATION)
        .setAudioFormat(fmt)
        .setBufferSizeInBytes(48_000 / 5 * 2) // 200 ms of mono PCM16
        .build()
      if (rec.state != AudioRecord.STATE_INITIALIZED) {
        rec.release()
        throw IllegalStateException("AudioRecord not initialized")
      }
      // VOICE_COMMUNICATION implies the effects on most devices; attach them
      // explicitly anyway — some OEM builds only enable what is asked for.
      if (AcousticEchoCanceler.isAvailable())
        voiceAec = AcousticEchoCanceler.create(rec.audioSessionId)?.apply { enabled = true }
      if (NoiseSuppressor.isAvailable())
        voiceNs = NoiseSuppressor.create(rec.audioSessionId)?.apply { enabled = voiceNsWanted }
      if (AutomaticGainControl.isAvailable())
        voiceAgc = AutomaticGainControl.create(rec.audioSessionId)?.apply { enabled = true }
      rec.startRecording()
      if (rec.recordingState != AudioRecord.RECORDSTATE_RECORDING) {
        releaseVoiceMicEffects()
        rec.release()
        throw IllegalStateException("startRecording did not stick")
      }
      voiceRecord = rec
      voiceThread = Thread({
        val buf = ByteArray(1920) // one 20 ms mono frame
        var errs = 0
        while (voiceWanted && voiceRecord === rec) {
          // Read a FULL frame per push — keeps the Rust framing trivial.
          var off = 0
          while (off < buf.size) {
            val n = rec.read(buf, off, buf.size - off)
            if (n <= 0) break
            off += n
          }
          if (off == buf.size) {
            errs = 0
            nativeVoiceAudio(buf.copyOf())
          } else {
            // ERROR_DEAD_OBJECT after a route change, or a stalled HAL: back off,
            // and after repeated failures rebuild the record instead of spinning.
            if (++errs >= 5) {
              ui { if (voiceWanted && voiceRecord === rec) { releaseVoiceMic(); ensureVoiceMic(0) } }
              break
            }
            Thread.sleep(20)
          }
        }
      }, "sona-voicemic").apply { start() }
    } catch (e: Exception) {
      android.util.Log.w("SonaMedia", "voice mic start (attempt $attempt): $e")
      // The HAL can refuse briefly right after the mode switch — retry, bounded.
      if (attempt < VOICE_RETRIES)
        Handler(Looper.getMainLooper()).postDelayed({ ensureVoiceMic(attempt + 1) }, VOICE_RETRY_MS)
    }
  }

  private fun releaseVoiceMicEffects() {
    voiceAec?.release(); voiceAec = null
    voiceNs?.release(); voiceNs = null
    voiceAgc?.release(); voiceAgc = null
  }

  /** Main thread only. Releases the record + effects; keeps mode/routing untouched. */
  private fun releaseVoiceMic() {
    val rec = voiceRecord
    voiceRecord = null
    if (rec != null) {
      try { rec.stop() } catch (_: Exception) {}
      rec.release()
    }
    releaseVoiceMicEffects()
    voiceThread = null
  }

  @JvmStatic
  // Any Context, not an Activity: a call can end with no Activity alive (the engine runs
  // on in its service), and everything here is the application's to do anyway.
  fun stopVoiceMic(ctx: Context) {
    voiceWanted = false
    micPromptShown = false
    voiceCtx = null
    // The hold and the proximity lock both end with the call. Stopping the service releases
    // the lock too (`onDestroy`), so a crash between here and there cannot leave the screen
    // blanked.
    CallAudioService.stop(ctx.applicationContext)
    ui {
      val am = ctx.getSystemService(Context.AUDIO_SERVICE) as AudioManager
      releaseVoiceMic()
      endRouteSession()
      // Leave in-call routing/mode with the call.
      if (Build.VERSION.SDK_INT >= 31) am.clearCommunicationDevice()
      else @Suppress("DEPRECATION") {
        if (am.isBluetoothScoOn) { am.stopBluetoothSco(); am.isBluetoothScoOn = false }
        am.isSpeakerphoneOn = false
      }
      am.mode = AudioManager.MODE_NORMAL
    }
  }

  // ── Voice-call playout (USAGE_VOICE_COMMUNICATION AudioTrack) ──────────────────
  //
  // The far end must NOT play through a MEDIA-usage stream (cpal/AAudio's default)
  // while the device sits in MODE_IN_COMMUNICATION: many OEM ROMs mute or heavily
  // duck media in call mode (observed as a completely silent call), media ignores
  // the earpiece↔speaker communication routing (so the loudspeaker toggle does
  // nothing), and the platform AEC never sees the far end as its cancellation
  // reference. A VOICE_COMMUNICATION AudioTrack is correct on all three counts.
  // Frames are pulled from Rust; the blocking `write` paces the loop at 20 ms.

  private var voiceTrack: AudioTrack? = null
  private var voicePlayThread: Thread? = null
  @Volatile private var voicePlayWanted = false

  @JvmStatic
  fun startVoicePlayout() {
    voicePlayWanted = true
    ui { ensureVoicePlayout(0) }
  }

  /** Main thread only. No-op while a track is healthily playing; rebuilds otherwise. */
  private fun ensureVoicePlayout(attempt: Int) {
    if (!voicePlayWanted) return
    voiceTrack?.let {
      if (it.playState == AudioTrack.PLAYSTATE_PLAYING) return
      releaseVoicePlayout() // died (route change) — rebuild below
    }
    try {
      val track = AudioTrack.Builder()
        .setAudioAttributes(
          AudioAttributes.Builder()
            .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
            .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
            .build()
        )
        .setAudioFormat(
          AudioFormat.Builder()
            .setSampleRate(48_000)
            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
            .setChannelMask(AudioFormat.CHANNEL_OUT_MONO)
            .build()
        )
        .setTransferMode(AudioTrack.MODE_STREAM)
        .setBufferSizeInBytes(48_000 / 5 * 2) // 200 ms of mono PCM16
        .build()
      if (track.state != AudioTrack.STATE_INITIALIZED) {
        track.release()
        throw IllegalStateException("AudioTrack not initialized")
      }
      voiceTrack = track
      track.play()
      voicePlayThread = Thread({
        val buf = ByteArray(1920) // one 20 ms mono frame
        var underruns = 0
        while (voicePlayWanted && voiceTrack === track) {
          if (nativeVoicePlayoutFrame(buf) > 0) {
            // Blocking write paces the loop at 20 ms. A negative result is
            // ERROR_DEAD_OBJECT (route change killed the track on some ROMs) —
            // rebuild in place instead of silently eating every later frame.
            if (track.write(buf, 0, buf.size) < 0) {
              ui { if (voicePlayWanted && voiceTrack === track) { releaseVoicePlayout(); ensureVoicePlayout(0) } }
              break
            }
            // Cheap (a counter read on the track), and checked here rather than in the
            // branch below because a track can starve while frames are still arriving —
            // which is precisely the choppy call, not the silent one.
            // The call can end between the write and this read: `releaseVoicePlayout`
            // (main thread) frees the track under this loop, and the read then throws —
            // uncaught on this thread it took the whole app down just after a hang-up.
            val n = try {
              track.underrunCount
            } catch (_: IllegalStateException) {
              break
            }
            if (n > underruns) {
              underruns = n
              nativeVoicePlayoutUnderrun()
            }
          } else {
            // Nothing to hand over: either the pump is holding frames back while it
            // rebuilds its cushion, or the far end has genuinely gone quiet. Let the
            // track play out what it holds instead of stuffing zero frames — writing
            // silence would keep the 200 ms track buffer permanently full, freezing
            // that much extra latency into the call.
            Thread.sleep(5)
          }
        }
      }, "sona-voiceplay").apply { start() }
    } catch (e: Exception) {
      android.util.Log.w("SonaMedia", "voice playout start (attempt $attempt): $e")
      if (attempt < VOICE_RETRIES)
        Handler(Looper.getMainLooper()).postDelayed({ ensureVoicePlayout(attempt + 1) }, VOICE_RETRY_MS)
    }
  }

  /** Main thread only. */
  private fun releaseVoicePlayout() {
    val track = voiceTrack
    voiceTrack = null
    if (track != null) {
      try { track.pause(); track.flush() } catch (_: Exception) {}
      track.release()
    }
    voicePlayThread = null
  }

  @JvmStatic
  fun stopVoicePlayout() {
    voicePlayWanted = false
    ui {
      releaseVoicePlayout()
      endRouteSession()
    }
  }

  // ── Call-audio routing: earpiece / loudspeaker / Bluetooth headset ─────────────
  //
  // One route model for the whole call. `chosenRoute` is the user's explicit pick
  // for THIS call (null = automatic). Automatic policy: a connected SCO headset wins
  // — someone who answers on their earbuds expects to hear the call there, not on a
  // phone pressed to nothing. An AudioDeviceCallback keeps it live mid-call: headset
  // appears → auto-route to it (unless the user chose otherwise); headset vanishes →
  // fall back to the earpiece and tell the UI. All calls run synchronously on the
  // JNI thread (AudioManager is thread-safe) so read-backs see the new route.

  @Volatile private var chosenRoute: String? = null

  // SONA-TELECOM — Core-Telecom owns route selection while a Telecom call is up
  // (internal/CALL_PLAN.md §7.4). This bridge keeps capture/playout and the platform AEC/NS; it
  // must NOT also drive setCommunicationDevice / SCO, or the two fight and the audio ends
  // up wherever the last writer put it. When Telecom owns the route, route requests are
  // forwarded to it and the reported route is the endpoint Telecom last named.
  @Volatile private var telecomOwnsRoute: Boolean = false
  @Volatile private var telecomRoute: String? = null

  /// Rust: a Telecom call was added (`true`) or ended (`false`).
  @JvmStatic
  fun setTelecomOwnsRoute(owned: Boolean) {
    telecomOwnsRoute = owned
    if (!owned) telecomRoute = null
  }

  /// TelecomBridge: the endpoint Telecom moved this call to.
  @JvmStatic
  fun onTelecomRoute(route: String) {
    telecomRoute = route
    routeCtx?.let { notifyRoute(it) }
  }
  private var routeCb: AudioDeviceCallback? = null
  private var routeCtx: Context? = null

  private fun scoDevice(am: AudioManager): AudioDeviceInfo? =
    am.getDevices(AudioManager.GET_DEVICES_OUTPUTS)
      .firstOrNull { it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO }

  private fun currentRoute(am: AudioManager): String {
    // Telecom's own answer wins whenever it has one: it is the authority, and reading
    // AudioManager back can lag (or contradict) the endpoint it just selected.
    telecomRoute?.let { return it }
    if (Build.VERSION.SDK_INT >= 31) {
      return when (am.communicationDevice?.type) {
        AudioDeviceInfo.TYPE_BLUETOOTH_SCO -> "bluetooth"
        AudioDeviceInfo.TYPE_BUILTIN_SPEAKER -> "speaker"
        AudioDeviceInfo.TYPE_WIRED_HEADSET, AudioDeviceInfo.TYPE_WIRED_HEADPHONES,
        AudioDeviceInfo.TYPE_USB_HEADSET -> "wired"
        else -> "earpiece"
      }
    }
    @Suppress("DEPRECATION")
    return when {
      am.isBluetoothScoOn -> "bluetooth"
      am.isSpeakerphoneOn -> "speaker"
      else -> "earpiece"
    }
  }

  /** {"bt": headset present, "bt_name": product name, "route": current} */
  @JvmStatic
  fun audioRoutesJson(ctx: Context): String {
    val am = ctx.getSystemService(Context.AUDIO_SERVICE) as AudioManager
    val sco = scoDevice(am)
    return org.json.JSONObject()
      .put("bt", sco != null)
      .put("bt_name", sco?.productName?.toString() ?: "")
      .put("route", currentRoute(am))
      .toString()
  }

  /** Explicit user pick for this call; returns the fresh routes JSON. */
  @JvmStatic
  fun setAudioRoute(ctx: Context, route: String): String {
    val am = ctx.getSystemService(Context.AUDIO_SERVICE) as AudioManager
    chosenRoute = route
    applyRoute(am, route)
    return audioRoutesJson(ctx)
  }

  private fun applyRoute(am: AudioManager, route: String) {
    // Proximity blanking belongs to the **earpiece** and nothing else: that is the route
    // where the phone is against a face. On speaker or a headset the user is looking at the
    // screen, and blanking it because a hand passed the sensor would be a fault of its own.
    // Set before the Telecom bail-out below, because the route is the user's either way.
    CallAudioService.setProximityActive(route == "earpiece")
    // Telecom owns the route: Rust forwards the user's pick through
    // TelecomBridge.requestRoute, and the result comes back as an endpoint event. Doing
    // it here as well is the fight §7.4 forbids.
    if (telecomOwnsRoute) return
    try {
      if (Build.VERSION.SDK_INT >= 31) {
        when (route) {
          "bluetooth" -> am.availableCommunicationDevices
            .firstOrNull { it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO }
            ?.let { am.setCommunicationDevice(it) }
          "speaker" -> am.availableCommunicationDevices
            .firstOrNull { it.type == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER }
            ?.let { am.setCommunicationDevice(it) }
          // Earpiece must be an EXPLICIT device pick: clearCommunicationDevice() means
          // "system default", and with a Bluetooth headset connected the default IS the
          // headset — the user's earpiece choice silently did nothing.
          else -> am.availableCommunicationDevices
            .firstOrNull { it.type == AudioDeviceInfo.TYPE_BUILTIN_EARPIECE }
            ?.let { am.setCommunicationDevice(it) }
            ?: am.clearCommunicationDevice()
        }
      } else @Suppress("DEPRECATION") {
        when (route) {
          "bluetooth" -> {
            am.isSpeakerphoneOn = false
            am.startBluetoothSco() // async; SCO comes up moments later
            am.isBluetoothScoOn = true
          }
          "speaker" -> {
            if (am.isBluetoothScoOn) { am.stopBluetoothSco(); am.isBluetoothScoOn = false }
            am.isSpeakerphoneOn = true
          }
          else -> {
            if (am.isBluetoothScoOn) { am.stopBluetoothSco(); am.isBluetoothScoOn = false }
            am.isSpeakerphoneOn = false
          }
        }
      }
    } catch (_: Exception) {
      // A refused route keeps the previous one; the UI re-reads actual state.
    }
  }

  private fun notifyRoute(ctx: Context) {
    try { nativeAudioRoute(audioRoutesJson(ctx)) } catch (_: Throwable) {}
  }

  /** Voice session came up: default to the headset when one is connected (unless the
   *  user already picked a route this call) and start watching for plug/unplug. */
  private fun beginRouteSession(ctx: Context) {
    val app = ctx.applicationContext
    val am = app.getSystemService(Context.AUDIO_SERVICE) as AudioManager
    if (routeCb == null) {
      routeCtx = app
      val cb = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(added: Array<out AudioDeviceInfo>) {
          if (added.any { it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO } && chosenRoute == null) {
            applyRoute(am, "bluetooth")
          }
          notifyRoute(app)
        }
        override fun onAudioDevicesRemoved(removed: Array<out AudioDeviceInfo>) {
          if (removed.any { it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO }) {
            if (chosenRoute == "bluetooth" || currentRoute(am) == "bluetooth") {
              chosenRoute = null // headset gone: automatic again, safe default
              applyRoute(am, "earpiece")
            }
          }
          notifyRoute(app)
        }
      }
      routeCb = cb
      am.registerAudioDeviceCallback(cb, null) // main-looper callbacks
    }
    if (!telecomOwnsRoute && chosenRoute == null && scoDevice(am) != null &&
      currentRoute(am) != "bluetooth"
    ) {
      applyRoute(am, "bluetooth")
      notifyRoute(app)
    }
  }

  // ── Call progress tones (JS-driven): outgoing ringback + end-of-call beep. ──────
  // ToneGenerator on STREAM_VOICE_CALL follows the call's audio route (earpiece / BT /
  // speaker) and stays audible in MODE_IN_COMMUNICATION, where MEDIA-stream playout is
  // silenced — the reason the webview can't play these itself on Android.
  private var ringbackGen: ToneGenerator? = null
  private var inAppRing: Ringtone? = null

  @JvmStatic
  fun callTone(ctx: Context, kind: String) {
    try {
      when (kind) {
        "ringback" -> {
          if (ringbackGen == null) {
            val tg = ToneGenerator(AudioManager.STREAM_VOICE_CALL, 70)
            tg.startTone(ToneGenerator.TONE_SUP_RINGTONE) // continuous; repeats until stopped
            ringbackGen = tg
          }
        }
        // Incoming ring while the app is on screen: the native CallStyle notification
        // (and its insistent ringtone) is deliberately skipped when focused, so the
        // in-app overlay plays the user's system ringtone itself. Same stream/usage as
        // the notification ring — silent mode and ring volume behave identically.
        "ring" -> startInAppRing(ctx)
        "end" -> {
          stopInAppRing()
          stopRingback()
          // One-shot: beep, then release once it has played out.
          val tg = ToneGenerator(AudioManager.STREAM_VOICE_CALL, 80)
          tg.startTone(ToneGenerator.TONE_PROP_BEEP2, 400)
          Handler(Looper.getMainLooper()).postDelayed({
            try { tg.release() } catch (_: Exception) {}
          }, 700)
        }
        else -> { stopRingback(); stopInAppRing() } // "stop"
      }
    } catch (_: Exception) {
      // A missing tone must never break the call.
    }
  }

  private fun startInAppRing(ctx: Context) {
    if (inAppRing != null) return
    val uri = RingtoneManager.getDefaultUri(RingtoneManager.TYPE_RINGTONE) ?: return
    val rt = RingtoneManager.getRingtone(ctx, uri) ?: return
    rt.audioAttributes = AudioAttributes.Builder()
      .setUsage(AudioAttributes.USAGE_NOTIFICATION_RINGTONE)
      .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION)
      .build()
    if (Build.VERSION.SDK_INT >= 28) rt.isLooping = true
    rt.play()
    inAppRing = rt
    if (Build.VERSION.SDK_INT < 28) loopInAppRing(rt) // no isLooping before P: re-play by hand
  }

  private fun loopInAppRing(rt: Ringtone) {
    Handler(Looper.getMainLooper()).postDelayed({
      if (inAppRing === rt) {
        try { if (!rt.isPlaying) rt.play() } catch (_: Exception) {}
        loopInAppRing(rt)
      }
    }, 1000)
  }

  private fun stopInAppRing() {
    inAppRing?.let { try { it.stop() } catch (_: Exception) {} }
    inAppRing = null
  }

  private fun stopRingback() {
    ringbackGen?.let { try { it.stopTone(); it.release() } catch (_: Exception) {} }
    ringbackGen = null
  }

  private fun endRouteSession() {
    if (voiceWanted || voicePlayWanted) return // other half of the call still live
    stopRingback() // audio session is over; stray tones must not outlive it
    stopInAppRing()
    routeCtx?.let { c ->
      routeCb?.let {
        try {
          (c.getSystemService(Context.AUDIO_SERVICE) as AudioManager)
            .unregisterAudioDeviceCallback(it)
        } catch (_: Exception) {}
      }
    }
    routeCb = null
    routeCtx = null
    chosenRoute = null
  }

  /**
   * Loudspeaker toggle for calls (mobile UI, no-headset path); the platform AEC keeps
   * running. Synchronous on the JNI thread so the read that follows sees the new
   * route immediately.
   */
  @JvmStatic
  fun setSpeakerphone(activity: Activity, on: Boolean) {
    val am = activity.getSystemService(Context.AUDIO_SERVICE) as AudioManager
    chosenRoute = if (on) "speaker" else "earpiece"
    applyRoute(am, chosenRoute!!)
  }

  @JvmStatic
  fun isSpeakerphoneOn(activity: Activity): Boolean {
    val am = activity.getSystemService(Context.AUDIO_SERVICE) as AudioManager
    return currentRoute(am) == "speaker"
  }
}

/**
 * Foreground service that keeps the **microphone** alive for the duration of a call.
 *
 * Android's while-in-use rule: a foreground service started while the app is in the
 * background never gets mic, camera or location, whatever type it declares. `CallRingService`
 * is started from a push wake, so it is always background-started, and the system says so:
 *
 * ```
 * W ActivityManager: Foreground service started from background can not have
 * location/camera/microphone access: service app.sona.messenger/.CallRingService
 * ```
 *
 * So the mic worked only while the UI was on screen and was revoked the moment the phone was
 * locked — the far end stopped hearing us while we went on hearing them, and the call then
 * fell into reconnect. Measured 2026-08-01 from the caller's log: connected, then 40 s later
 * `ending local call state (DeclinedHere) — holds: … reconnect=true`.
 *
 * This service exists to be started from [MediaBridge.startVoiceMic], which always runs with
 * an `Activity` and therefore in the foreground. Started there, it holds while-in-use mic
 * access for as long as it lives — across the screen locking, which is the whole point.
 *
 * It also owns the **proximity** lock, because the two have exactly the same lifetime: a
 * voice call that is using the earpiece. `PROXIMITY_SCREEN_OFF_WAKE_LOCK` blanks the screen
 * when the phone is at the ear, so a cheek cannot press anything. Released whenever audio
 * leaves the earpiece (speakerphone, headset) and when the call ends.
 */
class CallAudioService : Service() {
  companion object {
    private const val CHANNEL = "sona-call-audio"
    private const val NOTE_ID = 4408

    @Volatile private var live: CallAudioService? = null

    // A service started with `startForegroundService` and stopped before its
    // `onStartCommand` has called `startForeground` takes the whole app down
    // ("did not then call Service.startForeground()"), after the call it belonged to has
    // ended. The microphone's watchdog starts this every two seconds while the mic gives
    // nothing (permission refused), so a hang-up could land in that window: seen on the
    // emulator, the process killed half a second after leaving a group call. A stop that
    // finds a start still on its way leaves it to that start: `onStartCommand` goes into
    // the foreground as it must, sees the call is over, and stops itself.
    @Volatile private var wanted = false
    private val starting = java.util.concurrent.atomic.AtomicInteger(0)
    /** Every start ever asked for: a later start voids an earlier stop's fallback. */
    private val issued = java.util.concurrent.atomic.AtomicInteger(0)

    /** Start (or keep) the call-audio hold. **Must** be called from the foreground. */
    fun start(activity: Activity) {
      wanted = true
      val i = Intent(activity, CallAudioService::class.java)
      issued.incrementAndGet()
      starting.incrementAndGet()
      try {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) activity.startForegroundService(i)
        else activity.startService(i)
      } catch (_: Throwable) {
        // Refused (the app was backgrounded in the meantime): the call still runs, it just
        // loses the mic on lock — the state this fixes, not a new failure.
        starting.decrementAndGet()
      }
    }

    fun stop(ctx: Context) {
      wanted = false
      if (starting.get() > 0) {
        // Left to the start on its way. Should that start never arrive (the count leaked
        // by some path not seen), this hold and its notification must still not outlive
        // the call: long after any pending `onStartCommand` has run, a call still over —
        // and no start asked for since, which would have its own `onStartCommand` due —
        // stops the service anyway.
        val app = ctx.applicationContext
        val seen = issued.get()
        Handler(Looper.getMainLooper()).postDelayed({
          if (!wanted && issued.get() == seen) {
            starting.set(0)
            try {
              app.stopService(Intent(app, CallAudioService::class.java))
            } catch (_: Throwable) {
            }
          }
        }, 10_000L)
        return
      }
      try {
        ctx.stopService(Intent(ctx, CallAudioService::class.java))
      } catch (_: Throwable) {
      }
    }

    /** Earpiece → blank the screen near the ear. Speaker/headset → never. */
    fun setProximityActive(on: Boolean) {
      live?.applyProximity(on)
    }
  }

  private var proximity: PowerManager.WakeLock? = null

  override fun onBind(intent: Intent?): IBinder? = null

  /// Held only while the earpiece is the route. Acquiring it on speakerphone would blank the
  /// screen whenever anything passed the sensor — a pocket, a hand — during a call the user
  /// is looking at.
  private fun applyProximity(on: Boolean) {
    val pm = getSystemService(Context.POWER_SERVICE) as? PowerManager ?: return
    if (on) {
      if (proximity?.isHeld == true) return
      if (!pm.isWakeLockLevelSupported(PowerManager.PROXIMITY_SCREEN_OFF_WAKE_LOCK)) return
      try {
        @Suppress("DEPRECATION")
        val lock = pm.newWakeLock(
          PowerManager.PROXIMITY_SCREEN_OFF_WAKE_LOCK, "sona:call-proximity"
        )
        lock.setReferenceCounted(false)
        lock.acquire()
        proximity = lock
      } catch (_: Throwable) {
      }
    } else {
      try {
        proximity?.let { if (it.isHeld) it.release() }
      } catch (_: Throwable) {
      }
      proximity = null
    }
  }

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    live = this
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
      val nm = getSystemService(NotificationManager::class.java)
      if (nm?.getNotificationChannel(CHANNEL) == null) {
        nm?.createNotificationChannel(
          // MIN: the call itself is already announced by Telecom and the in-call UI. This
          // notification exists because a foreground service must have one, not to be read.
          NotificationChannel(CHANNEL, "Call audio", NotificationManager.IMPORTANCE_MIN)
            .apply { setShowBadge(false) }
        )
      }
    }
    val note: Notification =
      (if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O)
        Notification.Builder(this, CHANNEL) else @Suppress("DEPRECATION") Notification.Builder(this))
        .setContentTitle("Sona call")
        .setSmallIcon(R.drawable.ic_stat_sona)
        .setOngoing(true)
        .setVisibility(Notification.VISIBILITY_PRIVATE)
        .build()
    try {
      if (Build.VERSION.SDK_INT >= 34) {
        startForeground(
          NOTE_ID, note,
          android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE or
            android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_PHONE_CALL
        )
      } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
        startForeground(
          NOTE_ID, note, android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
        )
      } else {
        startForeground(NOTE_ID, note)
      }
    } catch (e: Throwable) {
      // A refused hold must not cost the call: stop, as always here. (Whether the platform
      // still counts this start as owing `startForeground` after refusing it is not
      // something this path has been seen to settle; it is unchanged.)
      android.util.Log.w("SonaMedia", "call-audio hold refused: $e")
      starting.decrementAndGet()
      // `startId`, not a plain stop: a newer start already on its way (a new call begun
      // meanwhile) still owes `startForeground`, and stopping under it would take the
      // app down. With an id that is no longer the latest, this does nothing.
      stopSelf(startId)
      return START_NOT_STICKY
    }
    // In the foreground now: a stop that came while this start was on its way is ours.
    if (starting.decrementAndGet() <= 0) {
      starting.set(0)
      if (!wanted) stopSelf(startId)
    }
    // START_STICKY would resurrect this with no call behind it after a process death.
    return START_NOT_STICKY
  }

  override fun onDestroy() {
    applyProximity(false)
    if (live === this) live = null
    try {
      stopForeground(STOP_FOREGROUND_REMOVE)
    } catch (_: Throwable) {
    }
    super.onDestroy()
  }
}

/**
 * Foreground service that hosts the MediaProjection (mandatory on Android 10+). Shows
 * a persistent "sharing your screen" notification — which is exactly the user-facing
 * signal we want anyway.
 */
class MediaProjectionService : Service() {
  companion object {
    /** Consent handed over from onActivityResult; consumed once. */
    @Volatile var consent: Pair<Int, Intent>? = null
    private const val CHANNEL = "sona-screenshare"
    private const val NOTE_ID = 4407
  }

  override fun onBind(intent: Intent?): IBinder? = null

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
      val nm = getSystemService(NotificationManager::class.java)
      nm?.createNotificationChannel(
        NotificationChannel(CHANNEL, "Screen sharing", NotificationManager.IMPORTANCE_LOW)
      )
    }
    val note: Notification =
      (if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O)
        Notification.Builder(this, CHANNEL) else @Suppress("DEPRECATION") Notification.Builder(this))
        .setContentTitle("Sona is sharing your screen")
        .setSmallIcon(android.R.drawable.ic_menu_share)
        .setOngoing(true)
        .build()
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
      startForeground(NOTE_ID, note,
        android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)
    } else {
      startForeground(NOTE_ID, note)
    }
    consent?.let { (code, data) ->
      consent = null
      MediaBridge.beginProjection(this, code, data)
    }
    return START_NOT_STICKY
  }

  override fun onDestroy() {
    stopForeground(STOP_FOREGROUND_REMOVE)
    super.onDestroy()
  }
}
