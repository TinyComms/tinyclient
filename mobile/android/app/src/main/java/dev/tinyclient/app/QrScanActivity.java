package dev.tinyclient.app;

import android.Manifest;
import android.annotation.SuppressLint;
import android.app.Activity;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.graphics.Color;
import android.graphics.ImageFormat;
import android.graphics.Matrix;
import android.graphics.SurfaceTexture;
import android.hardware.camera2.CameraAccessException;
import android.hardware.camera2.CameraCaptureSession;
import android.hardware.camera2.CameraCharacteristics;
import android.hardware.camera2.CameraDevice;
import android.hardware.camera2.CameraManager;
import android.hardware.camera2.CaptureRequest;
import android.hardware.camera2.params.StreamConfigurationMap;
import android.media.Image;
import android.media.ImageReader;
import android.os.Bundle;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.SystemClock;
import android.util.Log;
import android.util.Size;
import android.view.Gravity;
import android.view.Surface;
import android.view.TextureView;
import android.view.WindowManager;
import android.widget.Button;
import android.widget.FrameLayout;
import android.widget.TextView;

import java.nio.ByteBuffer;
import java.util.Arrays;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * The transfer sheet's QR scanner (crates/tinyclient/src/mobile/android/qr.rs): a Camera2
 * preview of the back camera, and a YUV_420_888 ImageReader whose luma plane goes to
 * {@link TinyPlatform#nativeDecodeQr} a few times a second. Pure Camera2, no Play Services.
 *
 * <p>Rust starts a scan by number ({@link #start}) on its own thread and asks its {@link #status}
 * until it is read (1), closed (2), there is no camera (3) or it failed (-1); then {@link #result}
 * and {@link #cancel}. Back, Cancel or leaving the app closes it.
 */
public final class QrScanActivity extends Activity {
    private static final String TAG = "tinyclient";
    private static final String EXTRA_ID = "dev.tinyclient.app.qr.id";
    /** Frames decoded no more often than this. */
    private static final long DECODE_EVERY_MS = 150;

    private static final class Scan {
        final AtomicInteger state = new AtomicInteger(0);
        volatile String text;
        volatile QrScanActivity shown;
    }

    private static final ConcurrentHashMap<Long, Scan> scans = new ConcurrentHashMap<>();

    /** Opens the scanner over the app for scan {@code id}. Returns at once. */
    public static void start(long id) {
        Scan scan = new Scan();
        scans.put(id, scan);
        TinyPlatform.ui().post(() -> {
            Activity activity = TinyPlatform.activity();
            if (scans.get(id) != scan || activity == null || activity.isFinishing()) {
                scan.state.compareAndSet(0, -1);
                return;
            }
            try {
                Intent intent = new Intent(activity, QrScanActivity.class);
                intent.putExtra(EXTRA_ID, id);
                activity.startActivity(intent);
            } catch (RuntimeException failure) {
                Log.w(TAG, "the QR scanner did not open", failure);
                scan.state.compareAndSet(0, -1);
            }
        });
    }

    /** 0 scanning, 1 read, 2 closed, 3 no camera, -1 failed. */
    public static int status(long id) {
        Scan scan = scans.get(id);
        return scan == null ? 2 : scan.state.get();
    }

    public static String result(long id) {
        Scan scan = scans.get(id);
        return scan == null ? null : scan.text;
    }

    public static void cancel(long id) {
        Scan scan = scans.remove(id);
        if (scan == null) {
            return;
        }
        scan.state.compareAndSet(0, 2);
        QrScanActivity shown = scan.shown;
        if (shown != null) {
            TinyPlatform.ui().post(shown::finish);
        }
    }

    static void cancelAll() {
        for (Long id : scans.keySet()) {
            cancel(id);
        }
    }

    private Scan scan;
    private TextureView preview;
    private HandlerThread thread;
    private Handler background;
    private CameraDevice camera;
    private CameraCaptureSession session;
    private ImageReader reader;
    private Size size;
    private volatile long lastDecodeMs;

    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        long id = getIntent().getLongExtra(EXTRA_ID, 0);
        scan = scans.get(id);
        if (scan == null) {
            finish();
            return;
        }
        scan.shown = this;
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);

        FrameLayout root = new FrameLayout(this);
        root.setBackgroundColor(Color.BLACK);
        preview = new TextureView(this);
        root.addView(preview, new FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT));

        TextView hint = new TextView(this);
        hint.setText("Point the camera at the transfer code on your other device.");
        hint.setTextColor(Color.WHITE);
        hint.setTextSize(16);
        hint.setGravity(Gravity.CENTER);
        hint.setBackgroundColor(0x99000000);
        int pad = (int) (16 * getResources().getDisplayMetrics().density);
        hint.setPadding(pad, pad, pad, pad);
        FrameLayout.LayoutParams hintAt = new FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.WRAP_CONTENT, Gravity.BOTTOM);
        hintAt.bottomMargin = pad * 4;
        root.addView(hint, hintAt);

        Button close = new Button(this);
        close.setText("Cancel");
        close.setOnClickListener(view -> finish());
        FrameLayout.LayoutParams closeAt = new FrameLayout.LayoutParams(FrameLayout.LayoutParams.WRAP_CONTENT, FrameLayout.LayoutParams.WRAP_CONTENT, Gravity.TOP | Gravity.START);
        closeAt.topMargin = pad * 3;
        closeAt.leftMargin = pad;
        root.addView(close, closeAt);
        setContentView(root);

        preview.setSurfaceTextureListener(new TextureView.SurfaceTextureListener() {
            @Override public void onSurfaceTextureAvailable(SurfaceTexture texture, int width, int height) {
                open();
            }
            @Override public void onSurfaceTextureSizeChanged(SurfaceTexture texture, int width, int height) {
                fit();
            }
            @Override public boolean onSurfaceTextureDestroyed(SurfaceTexture texture) {
                return true;
            }
            @Override public void onSurfaceTextureUpdated(SurfaceTexture texture) {}
        });
    }

    @Override
    protected void onPause() {
        super.onPause();
        // Leaving the scanner (home, another app) ends the scan; Rust gets "closed".
        if (!isFinishing()) {
            finish();
        }
    }

    @Override
    protected void onDestroy() {
        closeCamera();
        if (scan != null) {
            scan.state.compareAndSet(0, 2);
            scan.shown = null;
        }
        super.onDestroy();
    }

    private void end(int state) {
        if (scan != null) {
            scan.state.compareAndSet(0, state);
        }
        runOnUiThread(this::finish);
    }

    @SuppressLint("MissingPermission")
    private void open() {
        if (checkSelfPermission(Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            end(-1);
            return;
        }
        CameraManager manager = getSystemService(CameraManager.class);
        if (manager == null) {
            end(3);
            return;
        }
        try {
            String chosen = null;
            for (String id : manager.getCameraIdList()) {
                Integer facing = manager.getCameraCharacteristics(id).get(CameraCharacteristics.LENS_FACING);
                if (facing != null && facing == CameraCharacteristics.LENS_FACING_BACK) {
                    chosen = id;
                    break;
                }
                if (chosen == null) {
                    chosen = id;
                }
            }
            if (chosen == null) {
                end(3);
                return;
            }
            StreamConfigurationMap map = manager.getCameraCharacteristics(chosen).get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP);
            size = pick(map == null ? null : map.getOutputSizes(ImageFormat.YUV_420_888));
            thread = new HandlerThread("tinyclient-qr");
            thread.start();
            background = new Handler(thread.getLooper());
            reader = ImageReader.newInstance(size.getWidth(), size.getHeight(), ImageFormat.YUV_420_888, 2);
            reader.setOnImageAvailableListener(this::frame, background);
            manager.openCamera(chosen, new CameraDevice.StateCallback() {
                @Override public void onOpened(CameraDevice device) {
                    camera = device;
                    startSession();
                }
                @Override public void onDisconnected(CameraDevice device) {
                    device.close();
                    end(-1);
                }
                @Override public void onError(CameraDevice device, int error) {
                    Log.w(TAG, "the QR scanner's camera failed: " + error);
                    device.close();
                    end(-1);
                }
            }, background);
        } catch (CameraAccessException | RuntimeException failure) {
            Log.w(TAG, "the QR scanner's camera did not open", failure);
            end(-1);
        }
    }

    /** The size nearest 1280 x 720 without going past 1920 x 1080: enough modules, few bytes. */
    private static Size pick(Size[] sizes) {
        Size best = new Size(1280, 720);
        if (sizes == null || sizes.length == 0) {
            return best;
        }
        long target = 1280L * 720L;
        long bestOff = Long.MAX_VALUE;
        for (Size candidate : sizes) {
            if (candidate.getWidth() > 1920 || candidate.getHeight() > 1080) {
                continue;
            }
            long off = Math.abs((long) candidate.getWidth() * candidate.getHeight() - target);
            if (off < bestOff) {
                bestOff = off;
                best = candidate;
            }
        }
        return bestOff == Long.MAX_VALUE ? sizes[sizes.length - 1] : best;
    }

    private void startSession() {
        SurfaceTexture texture = preview.getSurfaceTexture();
        if (texture == null || camera == null) {
            end(-1);
            return;
        }
        texture.setDefaultBufferSize(size.getWidth(), size.getHeight());
        Surface shown = new Surface(texture);
        runOnUiThread(this::fit);
        try {
            CaptureRequest.Builder request = camera.createCaptureRequest(CameraDevice.TEMPLATE_PREVIEW);
            request.addTarget(shown);
            request.addTarget(reader.getSurface());
            request.set(CaptureRequest.CONTROL_AF_MODE, CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_PICTURE);
            camera.createCaptureSession(Arrays.asList(shown, reader.getSurface()), new CameraCaptureSession.StateCallback() {
                @Override public void onConfigured(CameraCaptureSession configured) {
                    session = configured;
                    try {
                        configured.setRepeatingRequest(request.build(), null, background);
                    } catch (CameraAccessException | RuntimeException failure) {
                        Log.w(TAG, "the QR scanner's preview did not start", failure);
                        end(-1);
                    }
                }
                @Override public void onConfigureFailed(CameraCaptureSession failed) {
                    end(-1);
                }
            }, background);
        } catch (CameraAccessException | RuntimeException failure) {
            Log.w(TAG, "the QR scanner's session did not start", failure);
            end(-1);
        }
    }

    /** Fills the view with the (portrait, so turned) preview without stretching it. */
    private void fit() {
        if (size == null || preview == null) {
            return;
        }
        float viewW = preview.getWidth();
        float viewH = preview.getHeight();
        if (viewW <= 0 || viewH <= 0) {
            return;
        }
        float contentW = size.getHeight();
        float contentH = size.getWidth();
        float scale = Math.max(viewW / contentW, viewH / contentH);
        Matrix matrix = new Matrix();
        matrix.setScale(contentW * scale / viewW, contentH * scale / viewH, viewW / 2f, viewH / 2f);
        preview.setTransform(matrix);
    }

    /** A camera frame, on the camera thread: its luma plane to Rust, now and then. */
    private void frame(ImageReader from) {
        Image image = from.acquireLatestImage();
        if (image == null) {
            return;
        }
        try {
            long now = SystemClock.uptimeMillis();
            if (now - lastDecodeMs < DECODE_EVERY_MS || scan == null || scan.state.get() != 0) {
                return;
            }
            lastDecodeMs = now;
            Image.Plane luma = image.getPlanes()[0];
            ByteBuffer buffer = luma.getBuffer();
            byte[] bytes = new byte[buffer.remaining()];
            buffer.get(bytes);
            String text = TinyPlatform.nativeDecodeQr(bytes, image.getWidth(), image.getHeight(), luma.getRowStride());
            if (text != null) {
                scan.text = text;
                end(1);
            }
        } catch (RuntimeException failure) {
            Log.w(TAG, "a QR frame could not be read", failure);
        } finally {
            image.close();
        }
    }

    private void closeCamera() {
        try {
            if (session != null) {
                session.close();
            }
            if (camera != null) {
                camera.close();
            }
            if (reader != null) {
                reader.close();
            }
        } catch (RuntimeException ignored) {
            // Closing twice, or after the camera service went away, is fine.
        }
        session = null;
        camera = null;
        reader = null;
        if (thread != null) {
            thread.quitSafely();
            thread = null;
        }
    }
}
