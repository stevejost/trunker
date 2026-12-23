package com.stevejost.trunker;

import android.content.Context;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyPermanentlyInvalidatedException;
import android.security.keystore.KeyProperties;
import android.util.AtomicFile;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileNotFoundException;
import java.io.FileOutputStream;
import java.io.IOException;
import java.math.BigInteger;
import java.nio.charset.StandardCharsets;
import java.security.GeneralSecurityException;
import java.security.KeyStore;
import java.security.MessageDigest;
import java.util.Arrays;
import javax.crypto.AEADBadTagException;
import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/**
 * Strings by key, each in a file encrypted with AES-256-GCM. The encryption key never leaves the
 * Android Keystore, and the files are never backed up. The key works while the phone is locked: the
 * scanner renews its sign-in with the screen off.
 */
final class SecretStore {

    private static final String KEYSTORE = "AndroidKeyStore";
    private static final String KEY_ALIAS = "trunker.secrets.v1";
    private static final String CIPHER = "AES/GCM/NoPadding";
    private static final int KEY_BITS = 256;
    /** GCM's tag length, and the nonce length the Keystore uses for it. */
    private static final int TAG_BITS = 128;
    private static final int NONCE_BYTES = 12;

    private final File directory;

    SecretStore(Context context) {
        directory = new File(context.getNoBackupFilesDir(), "secrets");
    }

    /** The secret, or null when there is none or it can never be read again. Throws when the Keystore fails, which may pass. */
    synchronized String get(String name) throws GeneralSecurityException, IOException {
        AtomicFile file = file(name);
        byte[] stored;
        try {
            stored = file.readFully();
        } catch (FileNotFoundException none) {
            return null;
        }
        SecretKey key = key();
        if (key == null || stored.length <= NONCE_BYTES) {
            file.delete();
            return null;
        }
        try {
            Cipher cipher = Cipher.getInstance(CIPHER);
            cipher.init(Cipher.DECRYPT_MODE, key, new GCMParameterSpec(TAG_BITS, stored, 0, NONCE_BYTES));
            cipher.updateAAD(name.getBytes(StandardCharsets.UTF_8));
            return new String(cipher.doFinal(stored, NONCE_BYTES, stored.length - NONCE_BYTES), StandardCharsets.UTF_8);
        } catch (AEADBadTagException | KeyPermanentlyInvalidatedException unreadable) {
            file.delete();
            return null;
        }
    }

    synchronized void set(String name, String value) throws GeneralSecurityException, IOException {
        SecretKey key = key();
        Cipher cipher = Cipher.getInstance(CIPHER);
        cipher.init(Cipher.ENCRYPT_MODE, key == null ? newKey() : key); // the Keystore picks a fresh nonce
        cipher.updateAAD(name.getBytes(StandardCharsets.UTF_8));
        ByteArrayOutputStream bytes = new ByteArrayOutputStream();
        bytes.write(cipher.getIV());
        bytes.write(cipher.doFinal(value.getBytes(StandardCharsets.UTF_8)));
        if (!directory.isDirectory() && !directory.mkdirs()) throw new IOException("cannot make the secrets directory");
        AtomicFile file = file(name);
        FileOutputStream out = file.startWrite();
        try {
            out.write(bytes.toByteArray());
            file.finishWrite(out);
        } catch (IOException error) {
            file.failWrite(out);
            throw error;
        }
    }

    synchronized void remove(String name) throws GeneralSecurityException {
        file(name).delete();
    }

    /** Forget every secret, and the key. */
    synchronized void clear() throws GeneralSecurityException, IOException {
        File[] files = directory.listFiles();
        if (files != null) Arrays.stream(files).forEach(File::delete);
        keystore().deleteEntry(KEY_ALIAS);
    }

    /** The names hold the server's address, so the file's name is their hash. */
    private AtomicFile file(String name) throws GeneralSecurityException {
        byte[] hash = MessageDigest.getInstance("SHA-256").digest(name.getBytes(StandardCharsets.UTF_8));
        return new AtomicFile(new File(directory, new BigInteger(1, hash).toString(16)));
    }

    private static KeyStore keystore() throws GeneralSecurityException, IOException {
        KeyStore keystore = KeyStore.getInstance(KEYSTORE);
        keystore.load(null);
        return keystore;
    }

    /** The encryption key; null before the first secret. */
    private static SecretKey key() throws GeneralSecurityException, IOException {
        return (SecretKey) keystore().getKey(KEY_ALIAS, null);
    }

    private static SecretKey newKey() throws GeneralSecurityException {
        KeyGenerator generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE);
        generator.init(new KeyGenParameterSpec.Builder(KEY_ALIAS, KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
            .setKeySize(KEY_BITS)
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .build());
        return generator.generateKey();
    }
}
