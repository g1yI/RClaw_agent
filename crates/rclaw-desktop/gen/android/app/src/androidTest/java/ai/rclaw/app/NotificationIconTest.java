package ai.rclaw.app;

import android.app.Notification;
import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.drawable.AnimationDrawable;
import android.graphics.drawable.Drawable;
import android.view.Display;

/** 直接绘制通知资源，覆盖原色、单色轮廓和息屏抽帧。无需启动服务或发送通知。 */
public final class NotificationIconTest {
    private static Bitmap render(Drawable icon) {
        Bitmap bitmap = Bitmap.createBitmap(96, 96, Bitmap.Config.ARGB_8888);
        icon.setBounds(0, 0, 96, 96);
        icon.draw(new Canvas(bitmap));
        if (bitmap.getPixel(48, 6) != Color.WHITE || Color.alpha(bitmap.getPixel(0, 0)) != 0) {
            throw new AssertionError("notification needs a solid white background and rounded corners");
        }
        return bitmap;
    }

    private static int treeHeight(Bitmap image, boolean monochrome) {
        int top = 96, bottom = -1;
        for (int y = 8; y < 88; y++) {
            for (int x = 20; x < 76; x++) {
                int pixel = image.getPixel(x, y);
                if (monochrome ? Color.alpha(pixel) < 200 : Color.green(pixel) - Color.red(pixel) > 35) {
                    top = Math.min(y, top);
                    bottom = y;
                }
            }
        }
        if (Math.abs(bottom - 80) > 3) throw new AssertionError("missing tree or displaced root");
        return bottom - top;
    }

    private static void verifyCycle(AnimationDrawable frames, boolean monochrome) {
        int duration = 0, first = 0, previous = 0, peak = 0;
        for (int i = 0; i < frames.getNumberOfFrames(); i++) {
            duration += frames.getDuration(i);
            int height = treeHeight(render(frames.getFrame(i)), monochrome);
            if (i == 0) first = height;
            else if (Math.abs(height - previous) > 6) throw new AssertionError("abrupt growth");
            peak = Math.max(peak, height);
            previous = height;
        }
        if (frames.isOneShot() || duration != 9100 || first > 35 || peak < 60 || Math.abs(previous - first) > 3) {
            throw new AssertionError("expected a seamless sapling-to-tree loop");
        }
    }

    public static void verify(Context context) {
        Notification idle = AppNotifications.builder(context, "test").build();
        Bitmap still = render(idle.getSmallIcon().loadDrawable(context));
        Bitmap logo = render(context.getDrawable(R.mipmap.ic_launcher));
        if (treeHeight(still, true) < 60 || !logo.sameAs(render(idle.getLargeIcon().loadDrawable(context)))
                || !still.sameAs(render(idle.publicVersion.getSmallIcon().loadDrawable(context)))) {
            throw new AssertionError("idle notification should show the full tree");
        }
        Notification busy = AppNotifications.builder(context, "test", true, AppNotifications.ANIMATED)
                .setContentText("private").setOnlyAlertOnce(true).build();
        AnimationDrawable small = (AnimationDrawable) busy.getSmallIcon().loadDrawable(context);
        AnimationDrawable large = (AnimationDrawable) busy.getLargeIcon().loadDrawable(context);
        verifyCycle(small, true);
        verifyCycle(large, false);

        int stepMs = context.getResources().getInteger(R.integer.rclaw_ambient_ms);
        long treeAt = 6L * stepMs;
        if (AppNotifications.nextFrameDelay(5, treeAt - 5, stepMs) != 5
                || AppNotifications.nextFrameDelay(5, treeAt + 5, stepMs) != 0
                || AppNotifications.nextFrameDelay(6, treeAt + 5, stepMs) != stepMs - 5) {
            throw new AssertionError("notification update skipped the full-grown tree");
        }
        // 华为状态栏 → 熄屏 / AOD → 亮屏仍锁定 → 解锁，不能中断或从嫩芽重播。
        int[] states = {Display.STATE_ON, Display.STATE_OFF, Display.STATE_DOZE,
                Display.STATE_DOZE_SUSPEND, Display.STATE_OFF, Display.STATE_ON, Display.STATE_ON};
        for (int i = 0; i < states.length; i++) {
            int frame = AppNotifications.busyFrame(states[i], true, i > 0 && i < 6,
                    (long) i * stepMs + 1, stepMs);
            if (frame != i) throw new AssertionError("Huawei icon stopped or restarted at " + i);
        }
        if (AppNotifications.busyFrame(Display.STATE_DOZE_SUSPEND, false, true, 3L * stepMs, stepMs) != 3
                || AppNotifications.busyFrame(Display.STATE_ON, false, true, 4L * stepMs, stepMs) != 4
                || AppNotifications.busyFrame(Display.STATE_ON, false, false, 0, stepMs) != AppNotifications.ANIMATED
                || AppNotifications.busyFrame(Display.STATE_OFF, false, true, 0, stepMs) != AppNotifications.ANIMATED) {
            throw new AssertionError("unexpected lock-screen or native animation mode");
        }
        for (int step = 0; step <= 9100 / stepMs; step++) {
            int frame = AppNotifications.busyFrame(Display.STATE_OFF, true, true,
                    (long) step * stepMs, stepMs);
            busy = AppNotifications.advanceBusyIcon(context, busy, frame);
            Notification lock = busy.publicVersion;
            int index = (step * stepMs % 9100) / small.getDuration(0);
            Bitmap expected = render(small.getFrame(index));
            if (!"private".contentEquals(busy.extras.getCharSequence(Notification.EXTRA_TEXT))
                    || (busy.flags & Notification.FLAG_ONLY_ALERT_ONCE) == 0
                    || lock.extras.getCharSequence(Notification.EXTRA_TEXT) != null
                    || !lock.extras.getBoolean(Notification.EXTRA_PROGRESS_INDETERMINATE)
                    || !expected.sameAs(render(busy.getSmallIcon().loadDrawable(context)))
                    || !expected.sameAs(render(lock.getSmallIcon().loadDrawable(context)))
                    || !render(large.getFrame(index)).sameAs(render(busy.getLargeIcon().loadDrawable(context)))
                    || !render(large.getFrame(index)).sameAs(render(lock.getLargeIcon().loadDrawable(context)))) {
                throw new AssertionError("ambient frame or redacted lock-screen version");
            }
        }
        busy = AppNotifications.advanceBusyIcon(context, busy, AppNotifications.ANIMATED);
        if (!(busy.getSmallIcon().loadDrawable(context) instanceof AnimationDrawable)
                || !(busy.publicVersion.getLargeIcon().loadDrawable(context) instanceof AnimationDrawable)) {
            throw new AssertionError("animation did not resume on wake");
        }
    }
}
