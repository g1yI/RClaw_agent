package ai.rclaw.app;

import android.app.Notification;
import android.content.Context;
import android.graphics.drawable.Icon;

final class AppNotifications {
    private AppNotifications() {}

    static Notification.Builder builder(Context context, String channel) {
        return builder(context, channel, false);
    }

    static Notification.Builder builder(Context context, String channel, boolean busy) {
        // 公开版只显示应用名和进度，不把消息或验证码网址带进锁屏。
        Notification redacted = withIcons(context, channel, busy)
                .setContentTitle(context.getString(R.string.app_name))
                .setVisibility(Notification.VISIBILITY_PUBLIC)
                .build();
        return withIcons(context, channel, busy)
                .setVisibility(Notification.VISIBILITY_PRIVATE)
                .setPublicVersion(redacted);
    }

    private static Notification.Builder withIcons(Context context, String channel, boolean busy) {
        Notification.Builder builder = new Notification.Builder(context, channel)
                .setSmallIcon(R.mipmap.ic_launcher)
                .setLargeIcon(Icon.createWithResource(context, R.mipmap.ic_launcher))
                .setColor(context.getColor(R.color.rclaw_tree));
        if (busy) builder.setProgress(0, 0, true);
        return builder;
    }
}
