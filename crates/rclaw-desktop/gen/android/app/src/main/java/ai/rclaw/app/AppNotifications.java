package ai.rclaw.app;

import android.app.Notification;
import android.content.Context;
import android.graphics.drawable.Icon;
import android.os.SystemClock;

final class AppNotifications {
    private AppNotifications() {}

    static Notification.Builder builder(Context context, String channel) {
        return builder(context, channel, false);
    }

    static Notification.Builder builder(Context context, String channel, boolean busy) {
        int icon = busy ? R.drawable.ic_stat_rclaw_busy : R.drawable.ic_stat_rclaw_tree;
        // 系统可能在息屏时停在动画首帧。复用已有的任务进度推送转动外环，
        // 不为图标单设计时器、唤醒设备或追加通知。
        int level = busy ? (int) (SystemClock.elapsedRealtime() % 12000) * 10000 / 12000 : 0;
        // 隐藏敏感内容的锁屏也使用树形标识，不把消息或验证码网址带进公开版。
        Notification redacted = withIcons(context, channel, icon, level)
                .setContentTitle(context.getString(R.string.app_name))
                .setVisibility(Notification.VISIBILITY_PUBLIC)
                .build();
        return withIcons(context, channel, icon, level)
                .setVisibility(Notification.VISIBILITY_PRIVATE)
                .setPublicVersion(redacted);
    }

    private static Notification.Builder withIcons(Context context, String channel, int icon, int level) {
        return new Notification.Builder(context, channel)
                .setSmallIcon(icon, level)
                .setColor(context.getColor(R.color.rclaw_tree))
                .setLargeIcon(Icon.createWithResource(context, R.mipmap.ic_launcher_round));
    }
}
