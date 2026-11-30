cbuffer CB0 : register(b0, space100) { uint4 cb0[4096]; };
uint cb0_word(uint w) { return cb0[w >> 2][w & 3]; }
struct VSOut { float4 pos : SV_Position; float4 param0 : PARAM0; };
VSOut main(float4 a0 : ATTR0) {
    uint v0 = 0;
    uint v1 = 0;
    uint v2 = 0;
    uint v3 = 0;
    uint v4 = asuint(a0.x);
    uint v5 = asuint(a0.y);
    uint v6 = asuint(a0.z);
    uint v7 = asuint(a0.w);
    uint s16 = 0;
    uint s17 = 0;
    uint s18 = 0;
    uint s19 = 0;
    s16 = cb0_word(0);
    s17 = cb0_word(1);
    s18 = cb0_word(2);
    s19 = cb0_word(3);
    v0 = asuint(asfloat(s16) * asfloat(v4));
    v1 = asuint(mad(asfloat(s17), asfloat(v5), asfloat(s19)));
    v2 = 0u;
    v3 = asuint(1.0f);
    float4 exp0_pos0 = float4(asfloat(v0), asfloat(v1), asfloat(v2), asfloat(v3));
    float4 exp1_param0 = float4(asfloat(v6), asfloat(v7), asfloat(v2), asfloat(v3));
    VSOut o;
    o.pos = float4(exp0_pos0.x, exp0_pos0.y, exp0_pos0.z, exp0_pos0.w);
    o.param0 = float4(exp1_param0.x, exp1_param0.y, exp1_param0.z, exp1_param0.w);
    return o;
}
