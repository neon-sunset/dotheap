#:sdk Microsoft.NET.Sdk.Web
#:property TargetFramework=net11.0
#:property PublishAot=false
#:property Features=runtime-async=on

using System.Runtime.CompilerServices;
using System.Threading.Channels;

class Probe
{
    static readonly TaskCompletionSource<int> Gate = new();
    static readonly Channel<int> Queue = Channel.CreateUnbounded<int>();
    static readonly ManualResetEventSlim Entered = new();

    [MethodImpl(MethodImplOptions.NoInlining)]
    static async Task<int> ReadGate(int[] values) => values[await Gate.Task.ConfigureAwait(false)];

    [MethodImpl(MethodImplOptions.NoInlining)]
    static async Task<int> Add() => 2 + await ReadGate([1]);

    [MethodImpl(MethodImplOptions.NoInlining)]
    static async ValueTask<int> ReadQueue() => 3 + await Queue.Reader.ReadAsync();

    [MethodImpl(MethodImplOptions.NoInlining)]
    static async Task<int> Consume() => 4 + await ReadQueue();

    static void Main()
    {
        var app = WebApplication.Create();
        app.Urls.Add("http://127.0.0.1:0");
        app.MapGet("/probe", () =>
        {
            Entered.Set();
            return Task.Delay(Timeout.Infinite);
        });
        app.Start();
        using var client = new HttpClient();
        var request = client.GetStringAsync(app.Urls.Single() + "/probe");
        if (!Entered.Wait(TimeSpan.FromSeconds(20))) throw new TimeoutException();
        var pending = Task.WhenAll(Add(), Consume());
        GC.Collect();
        Console.WriteLine($"ready {Environment.ProcessId}");
        Console.ReadLine();
        GC.KeepAlive(request);
        GC.KeepAlive(pending);
    }
}
