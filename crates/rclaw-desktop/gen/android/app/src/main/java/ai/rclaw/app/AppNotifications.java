package ai.rclaw.app;

import android.app.Notification;
import android.content.Context;
import android.graphics.drawable.Icon;

final class AppNotifications {
    private AppNotifications() {}

    static Notification.Builder builder(Context context, String channel) {
        // 隐藏敏感内容的锁屏也使用树形标识，不把消息或验证码网址带进公开版。
        Notification redacted = withIcons(context, channel)
                .setContentTitle(context.getString(R.string.app_name))
                .setVisibility(Notification.VISIBILITY_PUBLIC)
                .build();
        return withIcons(context, channel)
                .setVisibility(Notification.VISIBILITY_PRIVATE)
                .setPublicVersion(redacted);
    }

    private static Notification.Builder withIcons(Context context, String channel) {
        return new Notification.Builder(context, channel)
                .setSmallIcon(R.drawable.ic_stat_rclaw_tree)
                .setColor(context.getColor(R.color.rclaw_tree))
                .setLargeIcon(Icon.createWithResource(context, R.mipmap.ic_launcher_round));
    }
}
