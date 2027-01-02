package top.natsuu.mta

import android.app.AlarmManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.os.Build
import android.util.Log
import java.time.Instant
import java.io.File
import org.json.JSONArray
import org.json.JSONObject

data class ScheduledTrigger(
    val ruleId: String,
    val scheduledAtMs: Long,
    val autoStart: Boolean = true,
) {
    companion object {
        fun fromStatus(status: JSONObject): ScheduledTrigger? {
            if (status.has("enabled") && !status.optBoolean("enabled")) return null
            val ruleId = status.optString("id")
            val scheduledAtMs = status.optLong("nextTriggerEpochMs", Long.MIN_VALUE)
            if (ruleId.isEmpty() || scheduledAtMs == Long.MIN_VALUE) return null
            val autoStart = if (status.has("autoStart")) status.optBoolean("autoStart") else true
            return ScheduledTrigger(ruleId, scheduledAtMs, autoStart)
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

    private fun syncSchedules(context: Context, rules: List<ScheduledTrigger>, authoritative: Boolean = true): Boolean {
        val alarmManager = context.getSystemService(AlarmManager::class.java) ?: return false
        val stateFile = File(context.filesDir, "schedule-alarm-state.json")
        val previous = allSchedulesFromJson(stateFile.readTextOrNull())
        val evidence = ScheduleEvidence.read(evidenceFile(context))
        val ids = rules.map { it.ruleId }.toSet()
        (if (authoritative) previous.map { it.ruleId }.toSet() - ids else emptySet()).forEach {
            alarmManager.cancel(operation(context, it, 0L))
        }
        if (authoritative) evidence.retainRules(ids)
        val now = System.currentTimeMillis()
        evidence.collectMissed(now, now - android.os.SystemClock.elapsedRealtime())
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
        writeScheduleFile(stateFile, JSONArray(rules.map { rule ->
            JSONObject().put("id", rule.ruleId)
                .put("nextTriggerEpochMs", rule.scheduledAtMs)
                .put("autoStart", rule.autoStart)
        }).toString())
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
        writeScheduleFile(stateFile, JSONArray(remaining.map {
            JSONObject().put("id", it.ruleId).put("nextTriggerEpochMs", it.scheduledAtMs)
                .put("autoStart", it.autoStart)
        }).toString())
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
