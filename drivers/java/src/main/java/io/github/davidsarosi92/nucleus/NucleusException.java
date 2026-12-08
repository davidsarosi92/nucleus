// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package io.github.davidsarosi92.nucleus;

/**
 * An error from the server ({@link #code()} is the SQLSTATE, {@link #hint()} what to do
 * about it) or the driver.
 */
public class NucleusException extends RuntimeException {
    private static final long serialVersionUID = 1L;

    private final String code;
    private final String hint;

    public NucleusException(String message, String code) {
        this(message, code, null);
    }

    public NucleusException(String message, String code, String hint) {
        super(code == null ? message : message + " (" + code + ")");
        this.code = code;
        this.hint = hint;
    }

    public NucleusException(String message, Throwable cause) {
        super(message, cause);
        this.code = null;
        this.hint = null;
    }

    /** The connection failed (08006): {@code cause}, the network's. */
    static NucleusException lost(Throwable cause) {
        String why = cause.getMessage() != null ? cause.getMessage() : "the server closed it";
        return new NucleusException(cause, "connection lost: " + why, "08006");
    }

    /** No connection could be made to {@code where} (08001). */
    static NucleusException unreachable(String where, Throwable cause) {
        return new NucleusException(cause, "cannot connect to " + where + ": " + cause.getMessage(), "08001");
    }

    private NucleusException(Throwable cause, String message, String code) {
        super(message + " (" + code + ")", cause);
        this.code = code;
        this.hint = null;
    }

    /** The SQLSTATE, or null for a driver-side error. */
    public String code() {
        return code;
    }

    /**
     * What to do about it — the name meant, the cast that would work (protocol version 5),
     * or null.
     */
    public String hint() {
        return hint;
    }
}
