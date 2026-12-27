package top.natsuu.mta

import java.util.concurrent.CountDownLatch
import java.util.concurrent.ExecutionException
import java.util.concurrent.Executor
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException
import java.util.concurrent.atomic.AtomicInteger
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class NcnnOpenMpPinTest {
    private val direct = Executor { it.run() }

    @Test
    fun retriesFalseAndThrowingCallsThenCachesSuccess() {
        var calls = 0
        val errors = mutableListOf<Exception>()
        val pin = NcnnOpenMpPin(direct, {
            when (++calls) {
                1 -> false
                2 -> throw UnsatisfiedLinkError("missing JNI method")
                else -> true
            }
        }, { errors.add(it) })

        assertFalse(pin.ensurePinned())
        assertFalse(pin.ensurePinned())
        assertTrue(errors.single() is ExecutionException)
        assertTrue(errors.single().cause is UnsatisfiedLinkError)
        assertTrue(pin.ensurePinned())
        assertTrue(pin.ensurePinned())
        assertEquals(3, calls)
    }

    @Test
    fun eachReplacementWorkerRegistersItsOwnRoot() {
        val workers = mutableListOf<Thread>()
        var worker = Executors.newSingleThreadExecutor()
        val pin = NcnnOpenMpPin(Executor { worker.execute(it) }, {
            workers.add(Thread.currentThread())
            true
        }, { throw it })
        try {
            assertTrue(pin.ensurePinned())
            assertTrue(pin.ensurePinned())
            worker.shutdown()
            worker = Executors.newSingleThreadExecutor()
            assertTrue(pin.ensurePinned())
            assertEquals(2, workers.distinct().size)
            assertEquals(2, workers.size)
            assertFalse(workers.contains(Thread.currentThread()))
        } finally {
            worker.shutdownNow()
        }
    }

    @Test
    fun concurrentCallersShareOneRegistrationOnThePreparationWorker() {
        val worker = Executors.newSingleThreadExecutor()
        val callers = Executors.newFixedThreadPool(2)
        val submitted = CountDownLatch(2)
        val calls = AtomicInteger()
        val pin = NcnnOpenMpPin(Executor {
            worker.execute(it)
            submitted.countDown()
        }, {
            calls.incrementAndGet()
            submitted.await(5, TimeUnit.SECONDS)
        }, { throw it })
        try {
            val results = List(2) { callers.submit<Boolean> { pin.ensurePinned() } }
            for (result in results) assertTrue(result.get(10, TimeUnit.SECONDS))
            assertEquals(1, calls.get())
        } finally {
            callers.shutdownNow()
            worker.shutdownNow()
        }
    }

    @Test
    fun rejectionAndQueuedTimeoutAllowRetryAndCancelStaleWork() {
        val errors = mutableListOf<Exception>()
        var queued: Runnable? = null
        var submissions = 0
        var calls = 0
        val executor = Executor {
            when (++submissions) {
                1 -> throw RejectedExecutionException()
                2 -> queued = it
                else -> it.run()
            }
        }
        val pin = NcnnOpenMpPin(executor, {
            calls++
            true
        }, { errors.add(it) }, timeoutMs = 0)

        assertFalse(pin.ensurePinned())
        assertFalse(pin.ensurePinned())
        assertTrue(errors[0] is RejectedExecutionException)
        assertTrue(errors[1] is TimeoutException)
        requireNotNull(queued).run()
        assertEquals(0, calls)
        assertTrue(pin.ensurePinned())
        assertEquals(1, calls)
    }

    @Test
    fun timeoutLetsAnInFlightCallFinishAndKeepItsRegistration() {
        val worker = Executors.newSingleThreadExecutor()
        val started = CountDownLatch(1)
        val release = CountDownLatch(1)
        val calls = AtomicInteger()
        val executor = Executor { task ->
            val submitted = worker.submit(task)
            // Control when the zero-timeout wait begins, independently of CPU scheduling.
            if (release.count > 0) {
                assertTrue(started.await(5, TimeUnit.SECONDS))
            } else {
                submitted.get(5, TimeUnit.SECONDS)
            }
        }
        val pin = NcnnOpenMpPin(executor, {
            calls.incrementAndGet()
            started.countDown()
            release.await(5, TimeUnit.SECONDS)
        }, { assertTrue(it is TimeoutException) }, timeoutMs = 0)
        try {
            assertFalse(pin.ensurePinned())
            release.countDown()
            assertTrue(pin.ensurePinned())
            assertEquals(1, calls.get())
        } finally {
            release.countDown()
            worker.shutdownNow()
        }
    }

    @Test
    fun interruptedCallerRetainsItsInterruptStatus() {
        val pin = NcnnOpenMpPin(Executor {}, { true }, { assertTrue(it is InterruptedException) })
        Thread.currentThread().interrupt()
        try {
            assertFalse(pin.ensurePinned())
            assertTrue(Thread.currentThread().isInterrupted)
        } finally {
            Thread.interrupted()
        }
    }
}
