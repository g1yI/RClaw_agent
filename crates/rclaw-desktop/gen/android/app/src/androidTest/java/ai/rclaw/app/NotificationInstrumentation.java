package ai.rclaw.app;

import android.app.Activity;
import android.app.Instrumentation;
import android.app.Notification;
import android.app.NotificationManager;
import android.content.Context;
import android.content.Intent;
import android.graphics.drawable.AnimationDrawable;
import android.net.Uri;
import android.os.Bundle;
import android.os.SystemClock;
import android.service.notification.StatusBarNotification;
import org.json.JSONObject;
import java.util.UUID;

/** 在已允许通知的测试设备上执行：
 * adb shell am instrument -w ai.rclaw.app.test/ai.rclaw.app.NotificationInstrumentation */
public final class NotificationInstrumentation extends Instrumentation {
    private static final String QUESTION = "rclaw-notification-test-" + UUID.randomUUID();
    private static final String A = QUESTION + "-A";
    private static final String B = QUESTION + "-B";

    @Override
    public void onCreate(Bundle arguments) {
        super.onCreate(arguments);
        start();
    }

    @Override
    public void onStart() {
        Bundle result = new Bundle();
        int code = Activity.RESULT_CANCELED;
        try {
            Context context = getTargetContext();
            Notification idle = AppNotifications.builder(context, "test").build();
            Notification busy = AppNotifications.builder(context, "test", true).build();
            if (idle.getSmallIcon().loadDrawable(context) instanceof AnimationDrawable
                    || !(busy.getSmallIcon().loadDrawable(context) instanceof AnimationDrawable frames)
                    || frames.isOneShot() || frames.getNumberOfFrames() < 2
                    || !(busy.publicVersion.getSmallIcon().loadDrawable(context) instanceof AnimationDrawable)
                    || busy.publicVersion.iconLevel != busy.iconLevel) {
                throw new AssertionError("busy / idle / lock-screen icons");
            }
            NativeBridge.setContext(context);
            NotificationManager manager = context.getSystemService(NotificationManager.class);
            if (!manager.areNotificationsEnabled()) {
                throw new AssertionError("notifications are disabled on test device");
            }
            try {
                NativeBridge.setForeground(false);
                NativeBridge.notifyAskUser(QUESTION, "Test", "Question");
                NativeBridge.notifyTurnDone("desktop", A, 11, 19, "A19");
                NativeBridge.notifyTurnDone("desktop", B, 12, 22, "B22");
                NativeBridge.notifyTurnDone("other", A, 0, 0, "Other");
                Notification first = await(manager, "7:desktop:" + A, "A19");
                Notification second = await(manager, "7:desktop:" + B, "B22");
                if (first.contentIntent.equals(second.contentIntent)
                        || (first.flags & Notification.FLAG_AUTO_CANCEL) != 0) {
                    throw new AssertionError("notification targets are not independent");
                }
                NativeBridge.setForeground(true);
                await(manager, "7:desktop:" + A, "A19");
                Intent old = click(context, B);
                if (TurnNotifications.accept(context, new Intent(old).putExtra("ticket", "forged"))) {
                    throw new AssertionError("accepted forged intent");
                }
                NativeBridge.cancelTurnDone(A, 11, 20);
                await(manager, "7:desktop:" + A, null);
                await(manager, "7:desktop:" + B, "B22");
                NativeBridge.setForeground(false);
                NativeBridge.notifyTurnDone("desktop", A, 11, 19, "Late");
                NativeBridge.notifyTurnDone("desktop", B, 12, 23, "B23");
                Notification updated = await(manager, "7:desktop:" + B, "B23");
                if (second.contentIntent.equals(updated.contentIntent)) {
                    throw new AssertionError("a previous handle must not receive a new reply ticket");
                }
                if (TurnNotifications.accept(context, old)) throw new AssertionError("obsolete intent");
                NativeBridge.cancelTurnDone(B, 12, 22);
                NativeBridge.cancelTurnDone(B, 10, Long.MAX_VALUE);
                assertClick(context, B, 12, 23);
                SystemClock.sleep(300);
                await(manager, "7:desktop:" + A, null);
                await(manager, "7:desktop:" + B, "B23");
                NativeBridge.cancelTurnDone(B, 12, Long.MAX_VALUE);
                await(manager, "7:desktop:" + B, null);
                NativeBridge.notifyTurnDone("desktop", B, 12, 24, "Deleted");
                NativeBridge.notifyTurnDone("desktop", B, 13, 0, "Failed");
                NativeBridge.cancelTurnDone(B, 13, 25);
                await(manager, "7:desktop:" + B, "Failed");
                assertClick(context, B, 13, 0);
                await(manager, "7:desktop:" + B, null);
                NativeBridge.notifyTurnDone("desktop", A, 14, 27, "Previous record");
                await(manager, "7:desktop:" + A, "Previous record");
                Intent replaced = click(context, A);
                NativeBridge.cancelTurnDone(A, 15, 28);
                await(manager, "7:desktop:" + A, null);
                if (TurnNotifications.accept(context, replaced)) {
                    throw new AssertionError("accepted notification for a replaced record");
                }
                await(manager, "5:other:" + A, "Other");
                await(manager, QUESTION, "Question");
                code = Activity.RESULT_OK;
            } finally {
                NativeBridge.setForeground(true);
                NativeBridge.cancelTurnDone(A, 15, Long.MAX_VALUE);
                NativeBridge.cancelTurnDone(B, 12, Long.MAX_VALUE);
                NativeBridge.cancelTurnDone(B, 13, Long.MAX_VALUE);
                manager.cancel("5:other:" + A, 1002);
                NativeBridge.cancelAskUser(QUESTION);
            }
        } catch (Throwable error) {
            result.putString("error", error.toString());
        }
        finish(code, result);
    }

    // 只构造传给 Activity 的点击数据，不实际启动 Activity 或操作用户会话。
    private static Intent click(Context context, String chat) throws Exception {
        String stored = context.getSharedPreferences("rclaw_done", Context.MODE_PRIVATE)
                .getString(chat, null);
        return new Intent(context, MainActivity.class).setAction("ai.rclaw.app.TURN_DONE")
                .setData(Uri.fromParts("rclaw-turn", chat, null))
                .putExtra("ticket", new JSONObject(stored).getString("ticket"));
    }

    private static void assertClick(Context context, String chat, long record, long reply) throws Exception {
        Intent intent = click(context, chat);
        if (!TurnNotifications.accept(context, intent) || TurnNotifications.accept(context, intent)) {
            throw new AssertionError("invalid or replayed intent");
        }
        JSONObject target = new JSONObject(NativeBridge.takeDoneChat());
        if (!chat.equals(target.getString("chat_id")) || target.getLong("record_id") != record
                || target.getLong("reply_id") != reply || !NativeBridge.takeDoneChat().isEmpty()) {
            throw new AssertionError("wrong or repeated navigation");
        }
    }

    private static Notification await(NotificationManager manager, String tag, String expected) {
        long deadline = SystemClock.elapsedRealtime() + 3000;
        do {
            Notification found = null;
            for (StatusBarNotification active : manager.getActiveNotifications()) {
                if (tag.equals(active.getTag())) found = active.getNotification();
            }
            if (expected == null ? found == null : found != null
                    && expected.equals(found.extras.getString(Notification.EXTRA_TEXT))) return found;
            SystemClock.sleep(50);
        } while (SystemClock.elapsedRealtime() < deadline);
        throw new AssertionError("notification " + tag + " expected " + expected);
    }
}
