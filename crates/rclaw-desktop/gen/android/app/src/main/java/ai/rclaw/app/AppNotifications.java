package ai.rclaw.app;

import android.app.Notification;
import android.content.Context;
import android.content.res.TypedArray;
import android.graphics.drawable.Icon;

final class AppNotifications {
    static final int ANIMATED = -1;

    private AppNotifications() {}

    static Notification.Builder builder(Context context, String channel) {
        return builder(context, channel, false, ANIMATED);
    }

    static Notification.Builder builder(Context context, String channel, boolean busy, int frame) {
        int small = busy ? smallIcon(context, frame) : R.drawable.ic_stat_rclaw_tree;
        Icon large = busy ? largeIcon(context, frame) : Icon.createWithResource(context, R.mipmap.ic_launcher);
        // 隐藏敏感内容的锁屏也使用树形标识，不把消息或验证码网址带进公开版。
        Notification.Builder redacted = new Notification.Builder(context, channel)
                .setSmallIcon(small).setLargeIcon(large)
                .setColor(context.getColor(R.color.rclaw_tree))
                .setContentTitle(context.getString(R.string.app_name))
                .setVisibility(Notification.VISIBILITY_PUBLIC);
        if (busy) redacted.setProgress(0, 0, true);
        return new Notification.Builder(context, channel)
                .setSmallIcon(small).setLargeIcon(large)
                .setColor(context.getColor(R.color.rclaw_tree))
                .setVisibility(Notification.VISIBILITY_PRIVATE)
                .setPublicVersion(redacted.build());
    }

    // 亮屏固定一个动画资源 ID，更新进度文案时不改变动画。息屏取同一周期的静态帧。
    private static int smallIcon(Context context, int frame) {
        return frame == ANIMATED ? R.drawable.ic_stat_rclaw_busy
                : ambientIcon(context, R.array.ic_stat_rclaw_ambient, frame);
    }

    private static Icon largeIcon(Context context, int frame) {
        return Icon.createWithResource(context, frame == ANIMATED ? R.drawable.ic_large_rclaw_busy
                : ambientIcon(context, R.array.ic_large_rclaw_ambient, frame));
    }

    private static int ambientIcon(Context context, int array, int frame) {
        TypedArray icons = context.getResources().obtainTypedArray(array);
        try {
            return icons.getResourceId(frame % icons.length(), 0);
        } finally {
            icons.recycle();
        }
    }

    static Notification advanceBusyIcon(Context context, Notification current, int frame) {
        int small = smallIcon(context, frame);
        Icon large = largeIcon(context, frame);
        Notification redacted = Notification.Builder.recoverBuilder(context, current.publicVersion)
                .setSmallIcon(small).setLargeIcon(large).build();
        return Notification.Builder.recoverBuilder(context, current)
                .setSmallIcon(small).setLargeIcon(large).setPublicVersion(redacted).build();
    }
}
