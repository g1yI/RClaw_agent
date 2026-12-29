package ai.rclaw.app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.util.Log
import java.util.UUID
import org.json.JSONObject

/** 同一会话只保留最新提醒。所有发送、已读和点击串行，恢复 Activity 本身不算已读。 */
internal object TurnNotifications {
  private const val CHANNEL = "rclaw_done"
  private const val ID = 1002
  private const val ACTION = "ai.rclaw.app.TURN_DONE"
  private const val DESKTOP = "desktop"
  private const val TICKET = "ticket"
  private const val RECORD = "record_id"
  private const val REPLY = "reply_id"
  private var opened: JSONObject? = null

  // session.id 与 message.id 都自增。即便通知尚未送到，也必须记住抢先到达的已读回执。
  private data class Position(val record: Long, val reply: Long) {
    fun covers(next: Position) = (next.record > 0 && record > next.record) ||
      (record == next.record && (reply == Long.MAX_VALUE || (next.reply > 0 && reply >= next.reply)))
  }
  private val latest = mutableMapOf<String, Position>()

  private fun tag(channel: String, chat: String) = "${channel.length}:$channel:$chat"
  private fun routes(context: Context) = context.getSharedPreferences(CHANNEL, Context.MODE_PRIVATE)
  private fun route(context: Context, chat: String) =
    routes(context).getString(chat, null)?.let { JSONObject(it) }
  private fun JSONObject.position() = Position(getLong(RECORD), getLong(REPLY))

  // MainActivity 对外开放。仅用 Intent 传递索引和随机票据，导航参数从应用私有存储读取，
  // 进程重启后也能校验。每次点击更换票据，同一个 Intent 重放或 Activity 重建不能再领取。
  private fun desktopIntent(
    context: Context, chat: String, route: JSONObject, renew: Boolean
  ): PendingIntent {
    val ticket = UUID.randomUUID().toString()
    route.put(TICKET, ticket)
    check(routes(context).edit().putString(chat, route.toString()).commit())
    // data 隔离不同会话。新结果作废旧 PendingIntent，防止旧句柄跳到同名重建的记录。
    // 只有点击当前通知后才原地续票，保留用户稍后再次点击该通知的能力。
    val open = Intent(context, MainActivity::class.java).setAction(ACTION)
      .setData(Uri.fromParts("rclaw-turn", chat, null)).putExtra(TICKET, ticket)
    val flag = if (renew) PendingIntent.FLAG_UPDATE_CURRENT else PendingIntent.FLAG_CANCEL_CURRENT
    return PendingIntent.getActivity(context, 2, open, flag or PendingIntent.FLAG_IMMUTABLE)
  }

  @JvmStatic @Synchronized
  fun post(context: Context, channel: String, chat: String, record: Long, reply: Long, text: String) {
    if (text.isEmpty() || chat.isEmpty() || NativeBridge.isAppForeground()) return
    val manager = context.getSystemService(NotificationManager::class.java) ?: return
    val desktop = channel == DESKTOP
    val next = Position(record, reply)
    if (desktop && (latest[chat]?.covers(next) == true ||
        route(context, chat)?.position()?.covers(next) == true)) return
    manager.createNotificationChannel(NotificationChannel(
      CHANNEL, context.getString(R.string.done_channel), NotificationManager.IMPORTANCE_DEFAULT))
    if (NativeBridge.isAppForeground()) return
    val open = if (desktop) {
      desktopIntent(context, chat, JSONObject().put(RECORD, record).put(REPLY, reply), renew = false)
    } else {
      PendingIntent.getActivity(context, 2, Intent(context, MainActivity::class.java),
        PendingIntent.FLAG_IMMUTABLE)
    }
    val notification = AppNotifications.builder(context, CHANNEL)
      .setContentTitle(context.getString(R.string.turn_done_title))
      .setContentText(text)
      .setStyle(Notification.BigTextStyle().bigText(text))
      .setContentIntent(open)
      .setAutoCancel(!desktop)
      .build()
    manager.notify(tag(channel, chat), ID, notification)
    if (desktop && reply > 0) latest[chat] = next
  }

  @JvmStatic @Synchronized
  fun read(context: Context, chat: String, record: Long, reply: Long) {
    if (reply <= 0) return
    val read = Position(record, reply)
    if (latest[chat]?.covers(read) != true) latest[chat] = read
    if (reply == Long.MAX_VALUE && opened?.optString("chat_id") == chat &&
        opened?.optLong(RECORD) == record) opened = null
    val pending = route(context, chat)?.position() ?: return
    // 同步删除或清空可能绕过本机撤销入口。同名新记录已读时旧记录一定已失效。
    if (read.covers(pending)) cancel(context, chat)
  }

  private fun cancel(context: Context, chat: String) {
    context.getSystemService(NotificationManager::class.java)?.cancel(tag(DESKTOP, chat), ID)
    check(routes(context).edit().remove(chat).commit())
  }

  @JvmStatic @Synchronized
  fun accept(context: Context, intent: Intent?): Boolean {
    if (intent?.action != ACTION) return false
    return try {
      val data = intent.data ?: return false
      if (data.scheme != "rclaw-turn") return false
      val chat = data.schemeSpecificPart ?: return false
      val saved = route(context, chat) ?: return false
      if (saved.getString(TICKET) != intent.getStringExtra(TICKET)) return false
      val pos = saved.position()
      if (pos.reply > 0) {
        desktopIntent(context, chat, saved, renew = true)
      } else {
        // 临时失败消息没有可用于已读确认的消息 ID，只有点击它自己才撤销。
        cancel(context, chat)
      }
      opened = JSONObject().put("chat_id", chat).put(RECORD, pos.record).put(REPLY, pos.reply)
      true
    } catch (error: Exception) {
      Log.w("TurnNotifications", "忽略无效的任务通知请求", error)
      false
    }
  }

  @JvmStatic @Synchronized
  fun take(): String = opened?.toString().orEmpty().also { opened = null }
}
