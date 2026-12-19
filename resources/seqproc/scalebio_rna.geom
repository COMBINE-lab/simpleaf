header {
  efgdl = 2,
  name = "ScaleBio RNA",
}

bc1 = pad_to(b[8-9], 9, A)
#[hamming(1)] anchor = f[TCAGAGC]
umi = u[8]
bc2 = b[10]
cdna = r:

1{<bc1><anchor><umi><bc2>r:}
2{<cdna>}
-> 1{<bc1><bc2><umi>} 2{<cdna>}
