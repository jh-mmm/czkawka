// CediniaBackHelper.java
// Registers Android predictive back (API 34+ OnBackAnimationCallback) and
// API 33 OnBackInvokedCallback on the host NativeActivity, forwarding real-time
// swipe progress, cancellation, and invocation to Rust via CediniaFilePicker.
//
// Isolated static inner classes (Api34 / Api33) ensure classes introduced in
// API 33/34 are never resolved by ART's verifier on API 26-32 devices.

import android.app.Activity;
import android.os.Build;
import android.util.Log;
import android.window.BackEvent;
import android.window.OnBackAnimationCallback;
import android.window.OnBackInvokedCallback;
import android.window.OnBackInvokedDispatcher;
import java.lang.ref.WeakReference;

public final class CediniaBackHelper {
    private static final String TAG = "CediniaBackHelper";

    private static WeakReference<Activity> sRegisteredActivity = null;

    private CediniaBackHelper() {}

    /**
     * Register the platform predictive-back callback on the UI thread.
     * Must be called AFTER slint::android::init() so that our PRIORITY_DEFAULT
     * registration executes after SlintAndroidJavaHelper.attachInputView() on the
     * UI-thread queue (LIFO places ours ahead of Slint's fallback while keeping
     * Android's IME callback ahead of ours whenever the soft keyboard is shown).
     */
    public static void setup(final Activity activity) {
        if (Build.VERSION.SDK_INT < 33) {
            Log.i(TAG, "setup: API " + Build.VERSION.SDK_INT + " < 33, using Key.Back pipeline");
            return;
        }
        activity.runOnUiThread(new Runnable() {
            @Override
            public void run() {
                if (sRegisteredActivity != null && sRegisteredActivity.get() == activity) {
                    return;
                }
                try {
                    if (Build.VERSION.SDK_INT >= 34) {
                        Api34.register(activity);
                    } else {
                        Api33.register(activity);
                    }
                    sRegisteredActivity = new WeakReference<Activity>(activity);
                    Log.i(TAG, "setup: predictive back callback registered (API " + Build.VERSION.SDK_INT + ")");
                } catch (Throwable t) {
                    Log.e(TAG, "setup: failed to register back callback: " + t);
                }
            }
        });
    }

    /**
     * Move the app task to the background instead of finishing the Activity.
     * Mirrors Home-button behaviour so tapping the launcher resumes the live
     * instance with its scan results intact.
     */
    public static void moveTaskToBackground(final Activity activity) {
        activity.runOnUiThread(new Runnable() {
            @Override
            public void run() {
                try {
                    if (!activity.moveTaskToBack(true)) {
                        activity.finish();
                    }
                } catch (Throwable t) {
                    Log.e(TAG, "moveTaskToBackground failed: " + t);
                }
            }
        });
    }

    private static final class Api34 {
        private static OnBackAnimationCallback sCallback;

        static void register(Activity activity) {
            if (sCallback == null) {
                sCallback = new OnBackAnimationCallback() {
                    @Override
                    public void onBackStarted(BackEvent backEvent) {
                        try {
                            CediniaFilePicker.onBackGestureStarted(backEvent.getSwipeEdge());
                        } catch (Throwable t) {
                            Log.e(TAG, "onBackStarted error: " + t);
                        }
                    }

                    @Override
                    public void onBackProgressed(BackEvent backEvent) {
                        try {
                            CediniaFilePicker.onBackGestureProgressed(
                                    backEvent.getProgress(),
                                    backEvent.getSwipeEdge());
                        } catch (Throwable t) {
                            Log.e(TAG, "onBackProgressed error: " + t);
                        }
                    }

                    @Override
                    public void onBackCancelled() {
                        try {
                            CediniaFilePicker.onBackGestureCancelled();
                        } catch (Throwable t) {
                            Log.e(TAG, "onBackCancelled error: " + t);
                        }
                    }

                    @Override
                    public void onBackInvoked() {
                        try {
                            CediniaFilePicker.onBackGestureInvoked();
                        } catch (Throwable t) {
                            Log.e(TAG, "onBackInvoked error: " + t);
                        }
                    }
                };
            }
            activity.getOnBackInvokedDispatcher().registerOnBackInvokedCallback(
                    OnBackInvokedDispatcher.PRIORITY_DEFAULT,
                    sCallback);
        }
    }

    private static final class Api33 {
        private static OnBackInvokedCallback sCallback;

        static void register(Activity activity) {
            if (sCallback == null) {
                sCallback = new OnBackInvokedCallback() {
                    @Override
                    public void onBackInvoked() {
                        try {
                            CediniaFilePicker.onBackGestureInvoked();
                        } catch (Throwable t) {
                            Log.e(TAG, "onBackInvoked (API 33) error: " + t);
                        }
                    }
                };
            }
            activity.getOnBackInvokedDispatcher().registerOnBackInvokedCallback(
                    OnBackInvokedDispatcher.PRIORITY_DEFAULT,
                    sCallback);
        }
    }
}
