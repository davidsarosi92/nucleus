// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Diagnostics;
using System.Reflection;

namespace Nucleus.Data.Tests;

/// <summary>A test: a static method of <see cref="Tests"/>, void or a task.</summary>
[AttributeUsage(AttributeTargets.Method)]
internal sealed class TestAttribute : Attribute;

/// <summary>What this server or this environment does not have.</summary>
internal sealed class SkipException(string why) : Exception(why);

internal sealed class FailedException(string what) : Exception(what);

/// <summary>
/// Runs the tests, or those whose names contain one of the arguments, each under a time limit:
/// exit code 0 when none failed. The server is named by the environment (scripts/driver-tests.sh).
/// </summary>
internal static class Program
{
    private static readonly TimeSpan Limit = TimeSpan.FromSeconds(60);

    private static async Task<int> Main(string[] args)
    {
        int passed = 0, skipped = 0, failed = 0;
        var tests = typeof(Tests).GetMethods(BindingFlags.Static | BindingFlags.NonPublic)
            .Where(m => m.IsDefined(typeof(TestAttribute)))
            .Where(m => args.Length == 0 || args.Any(a => m.Name.Contains(a, StringComparison.OrdinalIgnoreCase)));
        Console.WriteLine($"Nucleus.Data on {System.Runtime.InteropServices.RuntimeInformation.FrameworkDescription}");
        foreach (var test in tests)
        {
            var clock = Stopwatch.StartNew();
            try
            {
                var run = Task.Run(async () =>
                {
                    if (Call(test) is Task t) await t;
                });
                if (await Task.WhenAny(run, Task.Delay(Limit)) != run)
                {
                    // Whatever hangs would hang the rest too.
                    Console.WriteLine($"FAILED  {test.Name}: did not end in {Limit.TotalSeconds} s; stopping here");
                    return 1;
                }
                await run;
                passed++;
                Console.WriteLine($"ok      {test.Name} ({clock.ElapsedMilliseconds} ms)");
            }
            catch (SkipException e)
            {
                skipped++;
                Console.WriteLine($"skipped {test.Name}: {e.Message}");
            }
            catch (Exception e)
            {
                failed++;
                Console.WriteLine($"FAILED  {test.Name}: {e}");
            }
        }
        Console.WriteLine($"{passed} passed, {failed} failed, {skipped} skipped");
        return failed == 0 && passed > 0 ? 0 : 1;
    }

    private static object? Call(MethodInfo m)
    {
        try
        {
            return m.Invoke(null, null);
        }
        catch (TargetInvocationException e) when (e.InnerException is not null)
        {
            System.Runtime.ExceptionServices.ExceptionDispatchInfo.Throw(e.InnerException);
            throw;
        }
    }
}
