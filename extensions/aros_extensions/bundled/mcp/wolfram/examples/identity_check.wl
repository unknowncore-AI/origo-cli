Clear[x];
$Assumptions = x > 0 && Element[x, Reals];
Print["Assumptions: ", $Assumptions];
Print["FullSimplify[Sqrt[x^2] == x]: ", FullSimplify[Sqrt[x^2] == x]];
