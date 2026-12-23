package com.stevejost.trunker;

import android.content.Context;
import android.util.AttributeSet;
import com.getcapacitor.CapacitorWebView;

/**
 * Capacitor's WebView, which can stay "visible" behind a locked screen.
 *
 * <p>Chromium slows a hidden page's timers, and freezes the page once it has been hidden and silent
 * for a minute (Blink's page_scheduler_impl.cc). A scanner is silent between calls, so its page would
 * freeze and lose its connection. A WebView's page counts as hidden when its window does, so while
 * the media service runs the page is not told that the window went away.
 */
public final class ScannerWebView extends CapacitorWebView {

    private boolean keepVisible = false;

    public ScannerWebView(Context context, AttributeSet attrs) {
        super(context, attrs);
        // By default Android may end a WebView's renderer before its app.
        setRendererPriorityPolicy(RENDERER_PRIORITY_IMPORTANT, false);
    }

    /** Keep the page visible whatever the window does, or tell it the truth again. */
    void keepVisible(boolean keep) {
        keepVisible = keep;
        super.onWindowVisibilityChanged(keep ? VISIBLE : getWindowVisibility());
    }

    @Override
    protected void onWindowVisibilityChanged(int visibility) {
        super.onWindowVisibilityChanged(keepVisible ? VISIBLE : visibility);
    }
}
