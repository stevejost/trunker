package com.stevejost.trunker;

import android.os.Bundle;
import android.webkit.WebView;
import androidx.activity.EdgeToEdge;
import androidx.activity.OnBackPressedCallback;
import com.getcapacitor.BridgeActivity;

/** The app's only screen: the WebView. */
public final class MainActivity extends BridgeActivity {

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        EdgeToEdge.enable(this);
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
