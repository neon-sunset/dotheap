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

    static async Task Run(Task resume, TaskCompletionSource started)
    {
        await resume;
        started.SetResult();
        while (true) Thread.SpinWait(1024);
    }

    sealed class Owner
    {
        public byte[] Payload = GC.AllocateArray<byte>(65536, pinned: true);
    }

    sealed class LiveLocal;
    static readonly Owner Cache = new();

    [MethodImpl(MethodImplOptions.NoInlining)]
    static void SaveAddress(Span<nuint> words) =>
        words[0] = Unsafe.As<byte[], nuint>(ref Cache.Payload);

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
        var resume = new TaskCompletionSource();
        var started = new TaskCompletionSource();
        var running = Run(resume.Task, started);
        new Thread(resume.SetResult) { IsBackground = true }.Start();
        started.Task.GetAwaiter().GetResult();
        var live = new LiveLocal();
        Span<nuint> words = stackalloc nuint[1];
        SaveAddress(words);
        GC.Collect();
        Console.WriteLine($"ready {Environment.ProcessId}");
        Console.ReadLine();
        Console.WriteLine(words[0]);
        GC.KeepAlive(live);
        GC.KeepAlive(running);
        GC.KeepAlive(request);
        GC.KeepAlive(pending);
    }
}
