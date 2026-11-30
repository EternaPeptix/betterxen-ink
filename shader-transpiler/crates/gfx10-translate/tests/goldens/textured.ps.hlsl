Texture2D<float4> tex1 : register(t1, space100);
SamplerState smp0 : register(s0, space100);
float4 main(float4 pos : SV_Position, float4 attr0 : PARAM0) : SV_Target0 {
    uint v2 = 0;
    uint v3 = 0;
    uint v4 = 0;
    uint v5 = 0;
    uint v6 = 0;
    uint v7 = 0;
    v2 = asuint(attr0.x);
    v3 = asuint(attr0.y);
    { float4 r = tex1.Sample(smp0, float2(asfloat(v2), asfloat(v3)));
      v4 = asuint(r.x);
      v5 = asuint(r.y);
      v6 = asuint(r.z);
      v7 = asuint(r.w);
    }
    v4 = asuint(asfloat(v4) * asfloat(v4));
    float4 exp0_mrt0 = float4(asfloat(v4), asfloat(v5), asfloat(v6), asfloat(v7));
    return float4(exp0_mrt0.x, exp0_mrt0.y, exp0_mrt0.z, exp0_mrt0.w);
}
