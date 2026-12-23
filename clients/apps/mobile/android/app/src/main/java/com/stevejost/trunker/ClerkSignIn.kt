package com.stevejost.trunker

import android.app.Activity
import com.clerk.api.Clerk
import com.clerk.api.ClerkConfigurationOptions
import com.clerk.api.credentials.shouldSuppressCredentialFlowError
import com.clerk.api.network.model.error.ClerkErrorResponse
import com.clerk.api.network.serialization.ClerkResult
import com.clerk.api.network.serialization.errorMessage
import com.clerk.api.session.GetTokenOptions
import com.clerk.api.sso.OAuthProvider
import java.io.IOException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull

/**
 * Signing in with Clerk's SDK, for clerk-auth.ts. Kotlin, unlike the rest
 * of the app, because the SDK's functions are suspending. The SDK keeps the
 * session in the app's private storage and renews it.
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
    private var configuredKey: String? = null

    /** Shows Google's account picker; on a phone that has none, Google's page in the browser. */
    @JvmStatic
    fun signIn(activity: Activity, publishableKey: String, answer: Answer) = request(activity, publishableKey, answer) {
        var result = Clerk.auth.signInWithGoogleOneTap()
        val problem = (result as? ClerkResult.Failure)?.takeUnless { it.shouldSuppressCredentialFlowError }?.throwable
        if (problem != null && problem !is IOException) {
            Diagnostics.log(activity, "account picker", "failed", problem.javaClass.simpleName)
            result = Clerk.auth.signInWithOAuth(OAuthProvider.GOOGLE)
        }
        if (result is ClerkResult.Failure) throw Failure(if (result.shouldSuppressCredentialFlowError) "it was cancelled" else words(result))
        if (Clerk.session == null) throw Failure("the account needs another step, which this app does not offer")
        null
    }

    /** A token from `template` that is not `replace`; null when nobody is signed in. */
    @JvmStatic
    fun token(activity: Activity, publishableKey: String, template: String, replace: String?, answer: Answer) = request(activity, publishableKey, answer) {
        if (Clerk.session == null) return@request null
        val kept = fetch(template, skipCache = false)
        if (kept != null && kept == replace) fetch(template, skipCache = true) else kept
    }

    /** Null when the session turned out to have ended. */
    private suspend fun fetch(template: String, skipCache: Boolean): String? =
        when (val result = Clerk.auth.getToken(GetTokenOptions(template, skipCache, EXPIRY_MARGIN_S))) {
            is ClerkResult.Success -> result.value
            is ClerkResult.Failure -> if (Clerk.session == null) null else throw Failure(words(result))
        }

    @JvmStatic
    fun signOut(activity: Activity, publishableKey: String, answer: Answer) = request(activity, publishableKey, answer) {
        val result = Clerk.auth.signOut()
        // Without a network the SDK still forgets the session on the phone.
        if (result is ClerkResult.Failure && Clerk.session != null) throw Failure(words(result))
        null
    }

    private fun request(activity: Activity, publishableKey: String, answer: Answer, work: suspend () -> String?) {
        scope.launch {
            val value = try {
                ready(activity, publishableKey)
                work()
            } catch (failure: Failure) {
                return@launch answer.failed(failure.message ?: "")
            } catch (error: IllegalArgumentException) {
                return@launch answer.failed("the server's sign-in settings are wrong")
            }
            answer.done(value)
        }
    }

    /** The SDK, set up for `publishableKey` and with its session read. */
    private suspend fun ready(activity: Activity, publishableKey: String) {
        if (configuredKey != publishableKey) {
            val options = ClerkConfigurationOptions(telemetryEnabled = false)
            if (configuredKey == null) Clerk.initialize(activity, publishableKey, options)
            else Clerk.switchConfiguration(activity, publishableKey, options)
            configuredKey = publishableKey
        }
        withTimeoutOrNull(READY_TIMEOUT_MS) { Clerk.isInitialized.first { it } }
            ?: throw Failure("the sign-in service does not answer")
    }

    private fun words(failure: ClerkResult.Failure<ClerkErrorResponse>): String = failure.errorMessage.trimEnd('.')
}
