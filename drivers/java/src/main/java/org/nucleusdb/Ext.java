// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb;

/**
 * A value of a registered type this driver has no Java type for: the type's name and the
 * value's binary (canonical) form.
 */
public record Ext(String typeName, byte[] data) {}
