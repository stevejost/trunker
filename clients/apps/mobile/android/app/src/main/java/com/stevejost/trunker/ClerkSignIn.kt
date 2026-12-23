package com.stevejost.trunker

import android.app.Activity
import androidx.credentials.ClearCredentialStateRequest
import androidx.credentials.CredentialManager
import androidx.credentials.exceptions.ClearCredentialException
import com.clerk.api.Clerk
import com.clerk.api.ClerkConfigurationOptions
import com.clerk.api.credentials.shouldSuppressCredentialFlowError
import com.clerk.api.network.model.error.ClerkErrorResponse
import com.clerk.api.network.serialization.ClerkResult
import com.clerk.api.network.serialization.errorMessage
import com.clerk.api.session.GetTokenOptions
import com.clerk.api.sso.OAuthProvider
import java.io.IOException
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull

/**
 * Signing in with Clerk's SDK, for clerk-auth.ts. Kotlin, unlike the rest
 * of the app, because the SDK's functions are suspending. The SDK keeps the
 * session in the app's private storage and renews it. It has room for one
 * Clerk instance, the one the app was built for (clerk-auth.ts).
 */
internal object ClerkSignIn {

    /** Longest wait for the SDK to read its session, or to fetch it the first time. */
    private const val READY_TIMEOUT_MS = 10_000L

    /** A token this close to its expiry is replaced: more than the page's own margin, client.ts's EXPIRY_MARGIN_MS. */
    private const val EXPIRY_MARGIN_S = 30L

    /** Hears once, on the main thread, how a request ended; `why` is in words for the user. */
    interface Answer {
        fun done(value: String?)

        fun failed(why: String)
    }

    private class Failure(message: String) : Exception(message)

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var configured = false
    /** The last sign-in begun. */
    @Volatile private var signingIn: Job? = null

    /** Shows Google's account picker; on a phone that has none, Google's page in the browser. Takes the place of a sign-in still open. */
    @JvmStatic
    fun signIn(activity: Activity, publishableKey: String, answer: Answer) {
        val older = signingIn
        signingIn = request(answer) {
            older?.cancelAndJoin()
            ready(activity, publishableKey)
            showSignIn(activity)
            null
        }
    }

    /** The user came back by the app's icon, which closes the browser over the app: the SDK does not notice, and would wait for ever. */
    @JvmStatic
    fun abandonSignIn() {
        signingIn?.cancel()
    }

    private suspend fun showSignIn(activity: Activity) {
        var result = Clerk.auth.signInWithGoogleOneTap()
        val problem = (result as? ClerkResult.Failure)?.takeUnless { it.shouldSuppressCredentialFlowError }?.throwable
        if (problem != null && problem !is IOException) {
            Diagnostics.log(activity, "account picker", "failed", problem.javaClass.simpleName)
            result = Clerk.auth.signInWithOAuth(OAuthProvider.GOOGLE)
        }
        if (result is ClerkResult.Failure) throw Failure(if (result.shouldSuppressCredentialFlowError) "it was cancelled" else words(result))
        if (Clerk.activeSession == null) throw Failure("the account needs another step, which this app does not offer")
    }

    /** A token from `template` that is not `replace`; null when nobody is signed in. */
    @JvmStatic
    fun token(activity: Activity, publishableKey: String, template: String, replace: String?, answer: Answer) = request(answer) {
        ready(activity, publishableKey)
        if (Clerk.activeSession == null) return@request null
        val kept = fetch(template, skipCache = false)
        if (kept != null && kept == replace) fetch(template, skipCache = true) else kept
    }

    /** Null when the session turned out to have ended. */
    private suspend fun fetch(template: String, skipCache: Boolean): String? =
        when (val result = Clerk.auth.getToken(GetTokenOptions(template, skipCache, EXPIRY_MARGIN_S))) {
            is ClerkResult.Success -> result.value
            is ClerkResult.Failure -> if (Clerk.activeSession == null) null else throw Failure(words(result))
        }

    /** Works without a network too: the SDK then forgets the session on the phone only. */
    @JvmStatic
    fun signOut(activity: Activity, publishableKey: String, answer: Answer) = request(answer) {
        try {
            ready(activity, publishableKey)
        } catch (failure: Failure) {
            // It had no session to read, or it would be ready.
            if (Clerk.session == null) return@request null
            throw failure
        }
        if (Clerk.session == null) return@request null
        val result = Clerk.auth.signOut()
        if (result is ClerkResult.Failure && Clerk.session != null) throw Failure(words(result))
        try {
            // Else the next sign-in may take the same account without asking.
            CredentialManager.create(activity).clearCredentialState(ClearCredentialStateRequest())
        } catch (error: ClearCredentialException) {
            Diagnostics.log(activity, "account picker", "not cleared", error.javaClass.simpleName)
        }
        null
    }

    /** Runs `work` and always answers: the page waits for it. */
    private fun request(answer: Answer, work: suspend () -> String?): Job =
        scope.launch {
            val value = try {
                work()
            } catch (failure: Failure) {
                return@launch answer.failed(failure.message ?: "")
            } catch (cancelled: CancellationException) {
                return@launch answer.failed("it was not finished")
            } catch (error: Exception) { // whatever the SDK throws must not end the app, and the sound
                return@launch answer.failed("the sign-in service failed (${error.javaClass.simpleName})")
            }
            answer.done(value)
        }

    /** The SDK, set up for `publishableKey` and with its session read. */
    private suspend fun ready(activity: Activity, publishableKey: String) {
        if (!configured) {
            Clerk.initialize(activity, publishableKey, ClerkConfigurationOptions(telemetryEnabled = false))
            configured = true
        }
        withTimeoutOrNull(READY_TIMEOUT_MS) { Clerk.isInitialized.first { it } }
            ?: throw Failure("the sign-in service does not answer")
    }

    private fun words(failure: ClerkResult.Failure<ClerkErrorResponse>): String = failure.errorMessage.trimEnd('.')
}
