// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb;

/** An interval: months, days and microseconds, kept apart (a month is not a fixed number of days). */
public record Interval(int months, int days, long micros) {}
