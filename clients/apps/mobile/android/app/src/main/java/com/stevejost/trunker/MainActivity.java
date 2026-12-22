package com.stevejost.trunker;

import android.content.Intent;
import android.graphics.Color;
import android.os.Bundle;
import android.webkit.WebView;
import androidx.activity.EdgeToEdge;
import androidx.activity.OnBackPressedCallback;
import androidx.activity.SystemBarStyle;
import com.getcapacitor.BridgeActivity;

/** The app's only screen: the WebView. */
public final class MainActivity extends BridgeActivity {

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        registerPlugin(TrunkerPlugin.class);
        // Android starts an ended app again with the intent that first opened it: a sign-in answer
        // counts once.
        boolean again = savedInstanceState != null || (getIntent().getFlags() & Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) != 0;
        if (again) setIntent(new Intent(this, MainActivity.class));
        super.onCreate(savedInstanceState);
        EdgeToEdge.enable(this, SystemBarStyle.dark(Color.TRANSPARENT), SystemBarStyle.dark(Color.TRANSPARENT));
        getOnBackPressedDispatcher().addCallback(this, new OnBackPressedCallback(true) {
            @Override
            public void handleOnBackPressed() {
                goBack();
            }
        });
    }

    /** Back through the page's screens, then out of the app without ending it: the page goes with the activity. */
    private void goBack() {
        WebView page = getBridge() == null ? null : getBridge().getWebView();
        if (page != null && page.canGoBack()) {
            page.goBack();
        } else {
            moveTaskToBack(true);
        }
    }
}
