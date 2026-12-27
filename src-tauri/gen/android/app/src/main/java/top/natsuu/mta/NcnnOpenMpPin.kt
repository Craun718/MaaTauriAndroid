package top.natsuu.mta

import java.util.concurrent.Executor
import java.util.concurrent.FutureTask
import java.util.concurrent.TimeUnit

/** Keep an OpenMP root registered on the process-lifetime preparation worker. */
internal class NcnnOpenMpPin(
    private val executor: Executor,
    private val pin: () -> Boolean,
    private val onFailure: (Exception) -> Unit,
    private val timeoutMs: Long = 5_000L,
) {
    // A replacement worker must register its own root. Only cache successful calls.
    private val pinned = ThreadLocal<Boolean>()

    private fun pinOnWorker(): Boolean {
        if (pinned.get() == true) return true
        if (!pin()) return false
        pinned.set(true)
        return true
    }

    /** Called from the session creation worker, never from the preparation executor. */
    fun ensurePinned(): Boolean {
        val task = FutureTask<Boolean> { pinOnWorker() }
        return try {
            executor.execute(task)
            task.get(timeoutMs, TimeUnit.MILLISECONDS)
        } catch (error: Exception) {
            // Skip queued work but let an in-flight native call finish and cache its result.
            task.cancel(false)
            if (error is InterruptedException) Thread.currentThread().interrupt()
            onFailure(error)
            false
        }
    }
}
