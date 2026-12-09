[RootSignature("RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED)")]
[numthreads(2, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    RaytracingAccelerationStructure tlas = ResourceDescriptorHeap[0];
    RWByteAddressBuffer outb = ResourceDescriptorHeap[1];

    RayDesc ray;
    ray.Origin = (id.x == 0u) ? float3(0.0, 0.0, 0.0) : float3(10.0, 10.0, 0.0);
    ray.Direction = float3(0.0, 0.0, 1.0);
    ray.TMin = 0.001;
    ray.TMax = 100.0;

    RayQuery<RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> q;
    q.TraceRayInline(tlas, 0u, 0xFFu, ray);
    while (q.Proceed()) {}

    uint hit = (q.CommittedStatus() == COMMITTED_TRIANGLE_HIT) ? 1u : 0u;
    float t = (hit != 0u) ? q.CommittedRayT() : -1.0;
    uint contrib = (hit != 0u) ? q.CommittedInstanceContributionToHitGroupIndex() : 0u;
    outb.Store4(id.x * 16u, uint4(hit, asuint(t), contrib, 0u));
}
