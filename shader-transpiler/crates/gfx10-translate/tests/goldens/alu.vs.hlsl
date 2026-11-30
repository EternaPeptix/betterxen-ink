struct VSOut { float4 pos : SV_Position; float4 param0 : PARAM0; };
VSOut main(float4 a0 : ATTR0, float4 a1 : ATTR1) {
    uint v4 = asuint(a0.x);
    uint v5 = asuint(a0.y);
    uint v6 = asuint(a0.z);
    uint v7 = asuint(a0.w);
    uint v8 = asuint(a1.x);
    uint v9 = asuint(a1.y);
    uint v10 = asuint(a1.z);
    uint v11 = asuint(a1.w);
    float4 exp0_pos0 = float4(asfloat(v4), asfloat(v5), asfloat(v6), asfloat(v7));
    float4 exp1_param0 = float4(asfloat(v8), asfloat(v9), asfloat(v10), asfloat(v11));
    VSOut o;
    o.pos = float4(exp0_pos0.x, exp0_pos0.y, exp0_pos0.z, exp0_pos0.w);
    o.param0 = float4(exp1_param0.x, exp1_param0.y, exp1_param0.z, exp1_param0.w);
    return o;
}
