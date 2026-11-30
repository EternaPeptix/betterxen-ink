float4 main(float4 pos : SV_Position, float4 attr0 : PARAM0, float4 attr1 : PARAM1) : SV_Target0 {
    uint v2 = 0;
    uint v3 = 0;
    uint v4 = 0;
    v2 = asuint(attr1.x);
    v3 = asuint(attr1.w);
    v4 = asuint(attr0.z);
    float4 exp0_mrt0 = float4(asfloat(v2), asfloat(v3), asfloat(v4), 0.0f);
    return float4(exp0_mrt0.x, exp0_mrt0.y, exp0_mrt0.z, exp0_mrt0.w);
}
