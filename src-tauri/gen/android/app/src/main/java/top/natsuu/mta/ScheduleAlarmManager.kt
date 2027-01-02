package top.natsuu.mta

import android.app.AlarmManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.os.Build
import android.util.Log
import java.time.Instant
import java.time.LocalTime
import java.time.ZoneId
import java.time.ZonedDateTime
import java.io.File
import org.json.JSONArray
import org.json.JSONObject

data class ScheduledTrigger(
    val ruleId: String,
    val scheduledAtMs: Long,
    val autoStart: Boolean = true,
    val trigger: JSONObject? = null,
) {
    companion object {
        fun fromStatus(status: JSONObject): ScheduledTrigger? {
            if (status.has("enabled") && !status.optBoolean("enabled")) return null
            val ruleId = status.optString("id")
            val scheduledAtMs = status.optLong("nextTriggerEpochMs", Long.MIN_VALUE)
            if (ruleId.isEmpty() || scheduledAtMs == Long.MIN_VALUE) return null
            val autoStart = if (status.has("autoStart")) status.optBoolean("autoStart") else true
            val trigger = status.optJSONObject("trigger")?.let { JSONObject(it.toString()) }
            return ScheduledTrigger(ruleId, scheduledAtMs, autoStart, trigger)
        }
    }
}

object ScheduleAlarmManager {
    private const val TAG = "MTASchedule"

    fun allSchedulesFromJson(json: String?): List<ScheduledTrigger> {
        if (json.isNullOrBlank()) return emptyList()
        return runCatching {
            val statuses = JSONArray(json)
            val triggers = mutableListOf<ScheduledTrigger>()
            for (index in 0 until statuses.length()) {
                val status = statuses.optJSONObject(index) ?: continue
                ScheduledTrigger.fromStatus(status)?.let(triggers::add)
            }
            triggers
        }.getOrDefault(emptyList())
    }

    fun schedulesFromJson(json: String?, now: Instant = Instant.now()): List<ScheduledTrigger> =
        allSchedulesFromJson(json).filter { it.scheduledAtMs > now.toEpochMilli() }

    private fun evidenceFile(context: Context) = File(context.filesDir, "schedule-evidence.json")

    @Synchronized
    fun markDelivered(context: Context, ruleId: String, scheduledAtMs: Long) {
        val evidence = ScheduleEvidence.read(evidenceFile(context))
        evidence.markDelivered(AlarmIdentity(ruleId, scheduledAtMs))
        writeScheduleFile(evidenceFile(context), evidence.json().toString())
    }

    @Synchronized
    fun sync(context: Context): Boolean {
        val json = RuntimeBridge.scheduleRulesJson() ?: return false
        return syncSchedules(context, allSchedulesFromJson(json))
    }

    @Synchronized
    fun resyncIfExactAlarmAllowed(context: Context) {
        val alarm = context.getSystemService(AlarmManager::class.java) ?: return
        val exactAllowed = Build.VERSION.SDK_INT < Build.VERSION_CODES.S || alarm.canScheduleExactAlarms()
        if (!exactAllowed) return
        val json = RuntimeBridge.scheduleRulesJson() ?: return
        syncSchedules(context, allSchedulesFromJson(json))
    }

    internal fun nextTriggerEpochMs(
        trigger: JSONObject,
        after: Instant,
        zoneId: ZoneId = ZoneId.systemDefault(),
    ): Long? {
        return when (trigger.optString("kind")) {
            "fixedTime" -> nextFixedTimeEpochMs(trigger, after, zoneId)
            "interval" -> nextIntervalEpochMs(trigger, after)
            else -> null
        }
    }

    private fun nextFixedTimeEpochMs(
        trigger: JSONObject,
        after: Instant,
        zoneId: ZoneId,
    ): Long? {
        val daysArray = trigger.optJSONArray("days") ?: return null
        val timesArray = trigger.optJSONArray("times") ?: return null
        val days = mutableSetOf<Int>()
        for (i in 0 until daysArray.length()) {
            days.add(daysArray.optInt(i))
        }
        val times = mutableListOf<LocalTime>()
        for (i in 0 until timesArray.length()) {
            val raw = timesArray.optString(i)
            val parts = raw.split(":")
            if (parts.size != 2) continue
            val hour = parts[0].toIntOrNull() ?: continue
            val minute = parts[1].toIntOrNull() ?: continue
            if (hour !in 0..23 || minute !in 0..59) continue
            times.add(LocalTime.of(hour, minute))
        }
        if (days.isEmpty() || times.isEmpty()) return null
        val afterDate = after.atZone(zoneId).toLocalDate()
        var earliest: Long? = null
        for (dayOffset in 0L..8L) {
            val date = afterDate.plusDays(dayOffset)
            if (date.dayOfWeek.value !in days) continue
            for (time in times) {
                val candidate = ZonedDateTime.of(date, time, zoneId).toInstant()
                if (candidate.isAfter(after)) {
                    val epochMs = candidate.toEpochMilli()
                    if (earliest == null || epochMs < earliest) {
                        earliest = epochMs
                    }
                }
            }
        }
        return earliest
    }

    private fun nextIntervalEpochMs(trigger: JSONObject, after: Instant): Long? {
        if (!trigger.has("startEpochMs")) return null
        val startEpochMs = trigger.optLong("startEpochMs")
        val intervalDays = trigger.optLong("intervalDays", 0L).coerceAtLeast(0L)
        val intervalHours = trigger.optLong("intervalHours", 0L).coerceAtLeast(0L)
        val intervalMinutes = intervalDays * 24L * 60L + intervalHours * 60L
        val afterMs = after.toEpochMilli()
        if (intervalMinutes == 0L || afterMs < startEpochMs) {
            return startEpochMs
        }
        val intervalMs = runCatching { Math.multiplyExact(intervalMinutes, 60_000L) }.getOrNull()
            ?: return null
        val steps = (afterMs - startEpochMs) / intervalMs + 1L
        return runCatching {
            Math.addExact(startEpochMs, Math.multiplyExact(steps, intervalMs))
        }.getOrNull()
    }

    internal fun recomputeExpiredSchedules(
        rules: List<ScheduledTrigger>,
        nowMs: Long,
        zoneId: ZoneId = ZoneId.systemDefault(),
    ): List<ScheduledTrigger> {
        val after = Instant.ofEpochMilli(nowMs)
        return rules.map { rule ->
            if (rule.scheduledAtMs > nowMs || rule.trigger == null) {
                rule
            } else {
                val recomputed = nextTriggerEpochMs(rule.trigger, after, zoneId)
                if (recomputed != null && recomputed > nowMs) {
                    rule.copy(scheduledAtMs = recomputed)
                } else {
                    rule
                }
            }
        }
    }

    private fun serializeRules(rules: List<ScheduledTrigger>): String =
        JSONArray(
            rules.map { rule ->
                JSONObject().put("id", rule.ruleId)
                    .put("nextTriggerEpochMs", rule.scheduledAtMs)
                    .put("autoStart", rule.autoStart)
                    .apply {
                        if (rule.trigger != null) put("trigger", rule.trigger)
                    }
            },
        ).toString()

    private fun syncSchedules(context: Context, rawRules: List<ScheduledTrigger>, authoritative: Boolean = true): Boolean {
        val alarmManager = context.getSystemService(AlarmManager::class.java) ?: return false
        val stateFile = File(context.filesDir, "schedule-alarm-state.json")
        val previous = allSchedulesFromJson(stateFile.readTextOrNull())
        val evidence = ScheduleEvidence.read(evidenceFile(context))
        val now = System.currentTimeMillis()
        // Collect missed evidence for previously armed slots before replacing them.
        evidence.collectMissed(now, now - android.os.SystemClock.elapsedRealtime())
        val rules = recomputeExpiredSchedules(rawRules, now)
        val ids = rules.map { it.ruleId }.toSet()
        (if (authoritative) previous.map { it.ruleId }.toSet() - ids else emptySet()).forEach {
            alarmManager.cancel(operation(context, it, 0L))
        }
        if (authoritative) evidence.retainRules(ids)
        val registeredModes = mutableSetOf<String>()
        val dueRules = rules.filter { it.scheduledAtMs > System.currentTimeMillis() }
        val registered = dueRules.filter { trigger ->
            runCatching { registeredModes.add(schedule(context, alarmManager, trigger)) }
                .onFailure {
                    alarmManager.cancel(operation(context, trigger.ruleId, 0L))
                    Log.e(TAG, "Could not register schedule ${trigger.ruleId}", it)
                }
                .isSuccess
        }
        val allRegistered = registered.size == dueRules.size
        evidence.alarmMode = registeredModes.singleOrNull() ?: if (registeredModes.isEmpty()) "none" else "mixed"
        evidence.replaceArmed(registered.map { AlarmIdentity(it.ruleId, it.scheduledAtMs) }, now)
        writeScheduleFile(evidenceFile(context), evidence.json().toString())
        writeScheduleFile(stateFile, serializeRules(rules))
        // Rust can be unavailable during boot; retain the outbox until it acknowledges a durable write.
        val iterator = evidence.missed.iterator()
        while (iterator.hasNext()) {
            val (identity, rebooted) = iterator.next()
            if (identity in evidence.delivered || runCatching {
                    RuntimeBridge.recordMissedSchedule(identity.ruleId, identity.scheduledAtMs, rebooted) != 0
                }.getOrDefault(false)) iterator.remove()
        }
        writeScheduleFile(evidenceFile(context), evidence.json().toString())
        return allRegistered
    }

    @Synchronized
    fun diagnostics(context: Context): String {
        val alarm = context.getSystemService(AlarmManager::class.java)
        val exact = Build.VERSION.SDK_INT < Build.VERSION_CODES.S || alarm?.canScheduleExactAlarms() == true
        val evidence = runCatching { ScheduleEvidence.read(evidenceFile(context)) }.getOrNull()
        return "scheduleAlarmMode=${evidence?.alarmMode ?: "unknown"}\nexactAlarmAllowed=$exact\nmissedPending=${evidence?.missed?.size ?: -1}\n"
    }

    @Synchronized
    fun isAutoStartAllowed(context: Context, ruleId: String): Boolean =
        allSchedulesFromJson(File(context.filesDir, "schedule-alarm-state.json").readTextOrNull())
            .find { it.ruleId == ruleId }?.autoStart ?: false

    @Synchronized
    fun syncFromLocalJson(context: Context, json: String?) {
        syncSchedules(context, allSchedulesFromJson(json), authoritative = false)
    }

    @Synchronized
    fun cancel(context: Context, ruleId: String) {
        context.getSystemService(AlarmManager::class.java)?.cancel(operation(context, ruleId, 0L))
        val evidence = ScheduleEvidence.read(evidenceFile(context))
        evidence.missed.keys.removeAll { it.ruleId == ruleId }
        evidence.armed.removeAll { it.ruleId == ruleId }
        evidence.delivered.removeAll { it.ruleId == ruleId }
        writeScheduleFile(evidenceFile(context), evidence.json().toString())
        val stateFile = File(context.filesDir, "schedule-alarm-state.json")
        val remaining = allSchedulesFromJson(stateFile.readTextOrNull()).filter { it.ruleId != ruleId }
        writeScheduleFile(stateFile, serializeRules(remaining))
    }

    internal fun scheduleWithExactAlarmCheck(
        canUseExact: Boolean,
        setExact: () -> Unit,
        setAlarmClock: () -> Unit,
    ): String {
        if (!canUseExact) {
            throw SecurityException("Exact alarm permission is not granted")
        }
        return try {
            setExact()
            "exact"
        } catch (error: SecurityException) {
            // Some OEM builds answer the capability check affirmatively and
            // still reject setExactAndAllowWhileIdle; try setAlarmClock only
            // when the system claims exact alarms are allowed.
            Log.w(TAG, "Exact alarm rejected; falling back to the alarm clock", error)
            setAlarmClock()
            "alarmClock"
        }
    }

    private fun schedule(context: Context, alarmManager: AlarmManager, trigger: ScheduledTrigger): String {
        val operation = operation(context, trigger.ruleId, trigger.scheduledAtMs)
        val canUseExact = Build.VERSION.SDK_INT < Build.VERSION_CODES.S ||
            alarmManager.canScheduleExactAlarms()
        return scheduleWithExactAlarmCheck(
            canUseExact = canUseExact,
            setExact = {
                alarmManager.setExactAndAllowWhileIdle(
                    AlarmManager.RTC_WAKEUP,
                    trigger.scheduledAtMs,
                    operation,
                )
            },
            setAlarmClock = {
                alarmManager.setAlarmClock(
                    AlarmManager.AlarmClockInfo(trigger.scheduledAtMs, null),
                    operation,
                )
            },
        )
    }

    private fun operation(context: Context, ruleId: String, scheduledAtMs: Long): PendingIntent {
        val intent = Intent(context, ScheduleReceiver::class.java)
            .setAction(ScheduleReceiver.ACTION_SCHEDULE_TRIGGER)
            .putExtra(ScheduleReceiver.EXTRA_RULE_ID, ruleId)
            .putExtra(ScheduleReceiver.EXTRA_SCHEDULED_TIME_MS, scheduledAtMs)
        return PendingIntent.getBroadcast(
            context,
            requestCode(ruleId),
            intent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
    }

    fun requestCode(ruleId: String): Int {
        return 1_000_000 + (ruleId.hashCode() and Int.MAX_VALUE) % 1_000_000_000
    }

    private fun File.readTextOrNull(): String? = runCatching {
        android.util.AtomicFile(this).openRead().bufferedReader().use { it.readText() }
    }.getOrNull()
}
