package ai.rclaw.app;

import android.app.Notification;
import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.drawable.Drawable;

/** 直接核对通知图标、忙碌进度与锁屏隐私，无需启动服务或发送通知。 */
public final class NotificationIconTest {
    private static Bitmap render(Drawable icon) {
        Bitmap bitmap = Bitmap.createBitmap(96, 96, Bitmap.Config.ARGB_8888);
        icon.setBounds(0, 0, 96, 96);
        icon.draw(new Canvas(bitmap));
        return bitmap;
    }

    public static void verify(Context context) {
        Bitmap logo = render(context.getDrawable(R.mipmap.ic_launcher));
        if (logo.getPixel(48, 6) != Color.WHITE || Color.alpha(logo.getPixel(0, 0)) != 0
                || Color.alpha(logo.getPixel(48, 24)) != 255) {
            throw new AssertionError("expected the white rounded launcher with an opaque tree");
        }
        verify(context, AppNotifications.builder(context, "test"), logo, false);
        verify(context, AppNotifications.builder(context, "test", true), logo, true);
        verify(context, AppNotifications.builder(context, "test", false), logo, false);
    }

    private static void verify(Context context, Notification.Builder builder, Bitmap logo, boolean busy) {
        Notification notification = builder.setContentText("private").build();
        if (notification.publicVersion == null
                || notification.publicVersion.extras.getCharSequence(Notification.EXTRA_TEXT) != null) {
            throw new AssertionError("lock screen must not include private text");
        }
        for (Notification version : new Notification[]{notification, notification.publicVersion}) {
            if (!logo.sameAs(render(version.getSmallIcon().loadDrawable(context)))
                    || !logo.sameAs(render(version.getLargeIcon().loadDrawable(context)))) {
                throw new AssertionError("icons must match the scaled launcher, including alpha");
            }
            if (version.extras.getBoolean(Notification.EXTRA_PROGRESS_INDETERMINATE) != busy) {
                throw new AssertionError("indeterminate progress should only appear while busy");
            }
        }
    }
}
